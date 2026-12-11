//! Standalone PostgreSQL v3.0 wire protocol server with Extended Query (`Parse`/`Bind`/`Describe`/
//! `Execute`/`Close`/`Flush`/`Sync`), authentication, TLS (`rustls`), connection and
//! idle-in-transaction timeouts, gated online `BACKUP`, and an HTTP metrics endpoint.
//!
//! Each client connection owns a `rizzdb_txn::Session`. Disconnecting or hitting the
//! idle-in-transaction timeout rolls back any open transaction and releases its MVCC snapshot pin
//! immediately.

mod copy;
mod protocol;
mod scram;
mod wire;

use std::fmt::Write as _;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rizzdb::{Database, DatabaseMetrics};
use rizzdb_core::{Error, Result};
use rizzdb_query::QueryMemoryPool;
use rizzdb_txn::Engine;
#[cfg(feature = "tls")]
use rustls::ServerConfig as RustlsServerConfig;
#[cfg(feature = "tls")]
use rustls_pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};

/// Maximum concurrent short-lived threads handling `max_connections` rejection handshakes
/// (so `SSLRequest` is answered cleanly without allowing unbounded thread creation).
const MAX_CONCURRENT_REJECTORS: usize = 16;

/// Default cap on concurrent client connections for [`ServerConfig::default`].
pub const DEFAULT_MAX_CONNECTIONS: usize = 128;
/// Default cooperative statement timeout for [`ServerConfig::default`].
pub const DEFAULT_STATEMENT_TIMEOUT: Duration = Duration::from_secs(30);
/// Default shared query memory limit for [`ServerConfig::default`] (256 MiB).
pub const DEFAULT_QUERY_MEMORY_LIMIT: usize = 256 * 1024 * 1024;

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
#[derive(Clone, Debug)]
pub struct AuthConfig {
    /// Optional required PostgreSQL username (`None` accepts any username with the right password).
    pub user: Option<String>,
    /// Required password (verified via `SCRAM-SHA-256` by default, or constant-time cleartext).
    pub password: String,
    /// Wire authentication method (defaults to [`AuthMethod::ScramSha256`]).
    pub method: AuthMethod,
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
#[derive(Clone, Debug)]
pub struct TlsConfig {
    /// PEM-encoded certificate chain.
    pub cert_pem: Vec<u8>,
    /// PEM-encoded private key (PKCS#8, PKCS#1, or SEC1).
    pub key_pem: Vec<u8>,
    /// When `true`, reject clients that send a plaintext startup without upgrading via `SSLRequest`.
    pub require_tls: bool,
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
    fn build_rustls(&self) -> Result<Arc<RustlsServerConfig>> {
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
        Ok(Arc::new(cfg))
    }
}

/// Configuration for [`Server`].
#[derive(Clone, Debug)]
pub struct ServerConfig {
    /// Socket address to bind (e.g. `"127.0.0.1:5432"` or `"127.0.0.1:0"` for an ephemeral port).
    pub listen_addr: String,
    /// Optional password authentication (`SCRAM-SHA-256` by default).
    pub auth: Option<AuthConfig>,
    /// Optional TLS configuration (`SSLRequest` -> `'S'`).
    pub tls: Option<TlsConfig>,
    /// Optional idle connection timeout (disconnects inactive clients).
    pub connection_timeout: Option<Duration>,
    /// Optional idle-in-transaction timeout (rolls back stalled transactions to free GC pins).
    pub idle_in_transaction_timeout: Option<Duration>,
    /// Optional HTTP metrics endpoint address (serves `/metrics`, `/metrics.json`, `/healthz`).
    pub metrics_addr: Option<String>,
    /// Optional cap on concurrent client connections (defaults to [`DEFAULT_MAX_CONNECTIONS`];
    /// `None` = unlimited).
    pub max_connections: Option<usize>,
    /// Optional cooperative statement timeout for wire queries (defaults to
    /// [`DEFAULT_STATEMENT_TIMEOUT`]; combined with `DatabaseConfig::statement_timeout` via min).
    pub statement_timeout: Option<Duration>,
    /// Optional shared query memory limit for wire queries when `DatabaseConfig::query_memory_limit`
    /// is unset (defaults to [`DEFAULT_QUERY_MEMORY_LIMIT`]; `None` = unlimited).
    pub query_memory_limit: Option<usize>,
    /// Optional root directory allowing online `BACKUP TO '<path>'` over `pgwire`.
    ///
    /// Defaults to `None` (disabled over the wire). When set, backup targets must resolve inside
    /// the canonicalized `backup_root` without parent-directory traversal or escaping symlinks.
    pub backup_root: Option<PathBuf>,
    /// Whether SQL `CHECKPOINT` and `COMPACT [TABLE] <name>` are allowed over `pgwire` (ADR-0054).
    ///
    /// Defaults to `false` so unprivileged wire clients cannot trigger repeated flushes or
    /// full-table compaction rewrites. When `false`, executing `CHECKPOINT` or `COMPACT` over
    /// Simple or Extended Query fails with PostgreSQL SQLSTATE `42501` (`insufficient_privilege`).
    pub allow_maintenance: bool,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            listen_addr: "127.0.0.1:5432".to_owned(),
            auth: None,
            tls: None,
            connection_timeout: None,
            idle_in_transaction_timeout: None,
            metrics_addr: None,
            max_connections: Some(DEFAULT_MAX_CONNECTIONS),
            statement_timeout: Some(DEFAULT_STATEMENT_TIMEOUT),
            query_memory_limit: Some(DEFAULT_QUERY_MEMORY_LIMIT),
            backup_root: None,
            allow_maintenance: false,
        }
    }
}

/// Server-level live counters exposed alongside [`DatabaseMetrics`] on the metrics endpoint.
#[derive(Debug, Default)]
pub struct ServerMetrics {
    /// Currently open client connections.
    pub connections_active: AtomicUsize,
    /// Total client connections accepted since server start.
    pub connections_total: AtomicU64,
    /// Connections rejected due to authentication or TLS policy failure.
    pub auth_failures: AtomicU64,
    /// Connections rejected due to `max_connections`.
    pub connections_rejected: AtomicU64,
    /// Connections terminated due to `connection_timeout`.
    pub connection_timeouts: AtomicU64,
    /// Connections terminated due to `idle_in_transaction_timeout`.
    pub idle_txn_timeouts: AtomicU64,
    /// Total SQL statements executed over the wire.
    pub queries_total: AtomicU64,
}

/// Snapshot of [`ServerMetrics`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ServerMetricsSnapshot {
    /// Currently open client connections.
    pub connections_active: u64,
    /// Total client connections accepted since server start.
    pub connections_total: u64,
    /// Connections rejected due to authentication or TLS policy failure.
    pub auth_failures: u64,
    /// Connections rejected due to `max_connections`.
    pub connections_rejected: u64,
    /// Connections terminated due to `connection_timeout`.
    pub connection_timeouts: u64,
    /// Connections terminated due to `idle_in_transaction_timeout`.
    pub idle_txn_timeouts: u64,
    /// Total SQL statements executed over the wire.
    pub queries_total: u64,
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
        }
    }
}

pub(crate) struct ServerRuntime {
    pub(crate) engine: Arc<Engine>,
    pub(crate) query_pool: Option<Arc<QueryMemoryPool>>,
    pub(crate) shutdown: Arc<AtomicBool>,
    pub(crate) auth: Option<AuthConfig>,
    #[cfg(feature = "tls")]
    pub(crate) tls_config: Option<Arc<RustlsServerConfig>>,
    pub(crate) require_tls: bool,
    pub(crate) connection_timeout: Option<Duration>,
    pub(crate) idle_in_transaction_timeout: Option<Duration>,
    pub(crate) statement_timeout: Option<Duration>,
    pub(crate) backup_root: Option<PathBuf>,
    pub(crate) allow_maintenance: bool,
    pub(crate) active_cancels:
        std::sync::Mutex<std::collections::HashMap<u32, (u32, Arc<AtomicBool>)>>,
    pub(crate) metrics: ServerMetrics,
}

impl ServerRuntime {
    fn db_metrics(&self) -> DatabaseMetrics {
        DatabaseMetrics {
            engine: self.engine.metrics(),
            query_memory_used_bytes: self.query_pool.as_ref().map_or(0, |p| p.used() as u64),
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
            "Client connections rejected due to max_connections.",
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
        out
    }

    fn render_json(&self) -> String {
        let db_json = self.db_metrics().to_json();
        let s = self.metrics.snapshot();
        // Inject `"server":{...}` before the final closing `}`.
        let prefix = db_json.strip_suffix('}').unwrap_or(&db_json);
        format!(
            "{prefix},\"server\":{{\"connections_active\":{},\"connections_total\":{},\"auth_failures\":{},\"connections_rejected\":{},\"connection_timeouts\":{},\"idle_txn_timeouts\":{},\"queries_total\":{}}}}}",
            s.connections_active,
            s.connections_total,
            s.auth_failures,
            s.connections_rejected,
            s.connection_timeouts,
            s.idle_txn_timeouts,
            s.queries_total,
        )
    }
}

/// A standalone PostgreSQL-wire server backed by a [`Database`].
pub struct Server;

impl Server {
    /// Binds a TCP listener (and optional HTTP metrics listener) and starts serving PostgreSQL
    /// v3.0 clients in the background.
    // Network I/O boundary (accept loop + per-client blocking TCP handlers) sits outside the
    // deterministic engine core (ADR-0011).
    #[allow(clippy::disallowed_methods)]
    pub fn start(db: Database, config: ServerConfig) -> Result<ServerHandle> {
        #[cfg(feature = "tls")]
        let tls_config = config
            .tls
            .as_ref()
            .map(TlsConfig::build_rustls)
            .transpose()?;
        #[cfg(not(feature = "tls"))]
        if config.tls.is_some() {
            return Err(Error::Unsupported {
                message: "TLS support requires the `tls` crate feature".to_owned(),
            });
        }
        let require_tls = config.tls.as_ref().is_some_and(|t| t.require_tls);

        let listener = TcpListener::bind(&config.listen_addr).map_err(|e| io_err("tcp_bind", e))?;
        let local_addr = listener.local_addr().map_err(|e| io_err("tcp_addr", e))?;
        listener
            .set_nonblocking(true)
            .map_err(|e| io_err("tcp_nonblocking", e))?;

        if !local_addr.ip().is_loopback() && config.auth.is_none() {
            eprintln!(
                "WARNING: rizzdb-server is bound to non-loopback address {local_addr} without authentication; configure AuthConfig / RIZZDB_PASSWORD and TLS before exposing to a network"
            );
        }

        let query_pool = db
            .query_memory_pool()
            .cloned()
            .or_else(|| config.query_memory_limit.map(QueryMemoryPool::new));
        let statement_timeout = match (config.statement_timeout, db.statement_timeout()) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };

        let shutdown = Arc::new(AtomicBool::new(false));
        let next_pid = Arc::new(AtomicU32::new(1));
        let runtime = Arc::new(ServerRuntime {
            engine: db.engine_arc(),
            query_pool,
            shutdown: Arc::clone(&shutdown),
            auth: config.auth,
            #[cfg(feature = "tls")]
            tls_config,
            require_tls,
            connection_timeout: config.connection_timeout,
            idle_in_transaction_timeout: config.idle_in_transaction_timeout,
            statement_timeout,
            backup_root: config.backup_root,
            allow_maintenance: config.allow_maintenance,
            active_cancels: std::sync::Mutex::new(std::collections::HashMap::new()),
            metrics: ServerMetrics::default(),
        });

        let (metrics_addr, metrics_thread) = if let Some(addr) = config.metrics_addr {
            let mlistener = TcpListener::bind(&addr).map_err(|e| io_err("metrics_bind", e))?;
            let maddr = mlistener
                .local_addr()
                .map_err(|e| io_err("metrics_addr", e))?;
            mlistener
                .set_nonblocking(true)
                .map_err(|e| io_err("metrics_nonblocking", e))?;
            let mruntime = Arc::clone(&runtime);
            let mthread = thread::Builder::new()
                .name("rizzdb-metrics".to_owned())
                .spawn(move || serve_metrics_loop(mlistener, mruntime))
                .map_err(|e| io_err("spawn_metrics", e))?;
            (Some(maddr), Some(mthread))
        } else {
            (None, None)
        };

        let max_connections = config.max_connections;
        let accept_runtime = Arc::clone(&runtime);
        let accept_thread = thread::Builder::new()
            .name("rizzdb-accept".to_owned())
            .spawn(move || {
                struct ActiveConnGuard(Arc<ServerRuntime>);
                impl Drop for ActiveConnGuard {
                    fn drop(&mut self) {
                        self.0
                            .metrics
                            .connections_active
                            .fetch_sub(1, Ordering::Relaxed);
                    }
                }
                struct RejectGuard(Arc<AtomicUsize>);
                impl Drop for RejectGuard {
                    fn drop(&mut self) {
                        self.0.fetch_sub(1, Ordering::Relaxed);
                    }
                }
                let rejecting = Arc::new(AtomicUsize::new(0));
                let mut clients: Vec<JoinHandle<()>> = Vec::new();
                while !accept_runtime.shutdown.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((stream, _peer)) => {
                            if let Some(cap) = max_connections
                                && accept_runtime
                                    .metrics
                                    .connections_active
                                    .load(Ordering::Relaxed)
                                    >= cap
                            {
                                accept_runtime
                                    .metrics
                                    .connections_rejected
                                    .fetch_add(1, Ordering::Relaxed);
                                if rejecting.fetch_add(1, Ordering::Relaxed)
                                    < MAX_CONCURRENT_REJECTORS
                                {
                                    let rej_count = Arc::clone(&rejecting);
                                    let rej_shutdown = Arc::clone(&accept_runtime.shutdown);
                                    if let Ok(h) = thread::Builder::new()
                                        .name("rizzdb-reject".to_owned())
                                        .spawn(move || {
                                            let _guard = RejectGuard(rej_count);
                                            reject_too_many_connections(stream, &rej_shutdown);
                                        })
                                    {
                                        clients.push(h);
                                    } else {
                                        rejecting.fetch_sub(1, Ordering::Relaxed);
                                    }
                                } else {
                                    rejecting.fetch_sub(1, Ordering::Relaxed);
                                }
                                continue;
                            }
                            let pid = next_pid.fetch_add(1, Ordering::Relaxed);
                            let client_rt = Arc::clone(&accept_runtime);
                            client_rt
                                .metrics
                                .connections_total
                                .fetch_add(1, Ordering::Relaxed);
                            client_rt
                                .metrics
                                .connections_active
                                .fetch_add(1, Ordering::Relaxed);
                            if let Ok(h) = thread::Builder::new()
                                .name(format!("rizzdb-conn-{pid}"))
                                .spawn(move || {
                                    let _active_guard = ActiveConnGuard(Arc::clone(&client_rt));
                                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                                        || {
                                            let _ = protocol::handle_client(
                                                stream,
                                                Arc::clone(&client_rt),
                                                pid,
                                            );
                                        },
                                    ));
                                })
                            {
                                clients.push(h);
                            } else {
                                accept_runtime
                                    .metrics
                                    .connections_active
                                    .fetch_sub(1, Ordering::Relaxed);
                            }
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            clients.retain(|h| !h.is_finished());
                            thread::sleep(Duration::from_millis(10));
                        }
                        Err(_) => break,
                    }
                }
                for h in clients {
                    let _ = h.join();
                }
            })
            .map_err(|e| io_err("spawn_accept", e))?;

        Ok(ServerHandle {
            db: Some(db),
            local_addr,
            metrics_addr,
            shutdown,
            runtime: Some(runtime),
            accept_thread: Some(accept_thread),
            metrics_thread,
        })
    }
}

/// Answers a client when `max_connections` is reached, handling an initial `SSLRequest` cleanly
/// (`'N'`) before returning PostgreSQL SQLSTATE `53300` so `sslmode=prefer/require` clients
/// receive a valid protocol error instead of framing corruption.
#[allow(clippy::disallowed_methods)]
fn reject_too_many_connections(tcp: TcpStream, shutdown: &AtomicBool) {
    let _ = tcp.set_nonblocking(false);
    let _ = tcp.set_nodelay(true);
    let _ = tcp.set_read_timeout(Some(Duration::from_millis(100)));
    let _ = tcp.set_write_timeout(Some(Duration::from_secs(2)));
    let mut stream = wire::ClientStream::plain(tcp);
    let deadline = Some(Instant::now() + Duration::from_secs(2));
    // Handle at most one SSLRequest negotiation round before emitting 53300 FATAL.
    for _ in 0..2 {
        match wire::read_startup_packet(&mut stream, shutdown, deadline) {
            Ok(wire::StartupPacket::SslRequest) => {
                if stream.write_all(b"N").is_err() || stream.flush().is_err() {
                    return;
                }
            }
            Ok(wire::StartupPacket::Startup { .. }) => {
                let _ = wire::write_fatal(&mut stream, "53300", "too many connections");
                let _ = stream.flush();
                return;
            }
            _ => return,
        }
    }
}

/// Handle to a running [`Server`]. Call [`ServerHandle::shutdown`] for a clean, fallible close.
pub struct ServerHandle {
    db: Option<Database>,
    local_addr: SocketAddr,
    metrics_addr: Option<SocketAddr>,
    shutdown: Arc<AtomicBool>,
    runtime: Option<Arc<ServerRuntime>>,
    accept_thread: Option<JoinHandle<()>>,
    metrics_thread: Option<JoinHandle<()>>,
}

impl ServerHandle {
    /// The bound PostgreSQL wire TCP address (useful when binding port `0`).
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// The bound HTTP metrics endpoint address, if configured.
    pub fn metrics_addr(&self) -> Option<SocketAddr> {
        self.metrics_addr
    }

    /// Captures a live snapshot of [`DatabaseMetrics`] for the server's database.
    pub fn database_metrics(&self) -> DatabaseMetrics {
        self.runtime
            .as_ref()
            .map_or_else(DatabaseMetrics::default, |r| r.db_metrics())
    }

    /// Captures a live snapshot of [`ServerMetricsSnapshot`].
    pub fn server_metrics(&self) -> ServerMetricsSnapshot {
        self.runtime
            .as_ref()
            .map_or_else(ServerMetricsSnapshot::default, |r| r.metrics.snapshot())
    }

    /// Stops accepting new connections, joins all client and metrics threads (rolling back any
    /// uncommitted transactions and releasing their session pins), drops the shared runtime, and
    /// closes the underlying [`Database`] so `LOCK` is released immediately.
    pub fn shutdown(mut self) -> Result<()> {
        self.shutdown.store(true, Ordering::Release);
        if let Some(t) = self.accept_thread.take() {
            let _ = t.join();
        }
        if let Some(t) = self.metrics_thread.take() {
            let _ = t.join();
        }
        // Drop the server's Arc<Engine> reference before closing Database so LOCK releases now.
        let _ = self.runtime.take();
        if let Some(db) = self.db.take() {
            db.close()?;
        }
        Ok(())
    }
}

impl Drop for ServerHandle {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        if let Some(t) = self.accept_thread.take() {
            let _ = t.join();
        }
        if let Some(t) = self.metrics_thread.take() {
            let _ = t.join();
        }
        let _ = self.runtime.take();
    }
}

#[allow(clippy::disallowed_methods)]
fn serve_metrics_loop(listener: TcpListener, runtime: Arc<ServerRuntime>) {
    while !runtime.shutdown.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((mut stream, _peer)) => {
                let _ = stream.set_nonblocking(false);
                let _ = handle_metrics_http(&mut stream, &runtime);
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(10));
            }
            Err(_) => break,
        }
    }
}

fn handle_metrics_http(stream: &mut TcpStream, runtime: &ServerRuntime) -> io::Result<()> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let mut buf = [0u8; 2048];
    let n = stream.read(&mut buf)?;
    if n == 0 {
        return Ok(());
    }
    let req = String::from_utf8_lossy(&buf[..n]);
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
        ("GET", "/healthz") => ("200 OK", "text/plain; charset=utf-8", "ok\n".to_owned()),
        _ => (
            "404 Not Found",
            "text/plain; charset=utf-8",
            "not found\n".to_owned(),
        ),
    };
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(resp.as_bytes())?;
    stream.flush()
}

pub(crate) fn io_err(op: &'static str, err: io::Error) -> Error {
    Error::Io {
        op,
        file: String::new(),
        message: err.to_string(),
    }
}

/// Deterministic in-memory `pgwire` fuzz harness driving startup/SSL/Cancel framing,
/// authentication, Simple Query, and Extended Query (`Parse`, `Bind`, `Describe`, `Execute`,
/// `Close`, `Flush`, `Sync`, `Terminate`) over `data` without opening OS sockets.
#[doc(hidden)]
pub fn fuzz_pgwire_bytes(
    db: &Database,
    auth: Option<AuthConfig>,
    allow_maintenance: bool,
    data: &[u8],
) -> Vec<u8> {
    const MAX_FUZZ_WIRE_BYTES: usize = 256 * 1024;
    if data.len() > MAX_FUZZ_WIRE_BYTES {
        return Vec::new();
    }
    let query_pool = db
        .query_memory_pool()
        .cloned()
        .or_else(|| Some(QueryMemoryPool::new(4 * 1024 * 1024)));
    let runtime = Arc::new(ServerRuntime {
        engine: db.engine_arc(),
        query_pool,
        shutdown: Arc::new(AtomicBool::new(false)),
        auth,
        #[cfg(feature = "tls")]
        tls_config: None,
        require_tls: false,
        connection_timeout: Some(Duration::from_secs(1)),
        idle_in_transaction_timeout: Some(Duration::from_secs(1)),
        statement_timeout: Some(Duration::from_millis(50)),
        backup_root: None,
        allow_maintenance,
        active_cancels: std::sync::Mutex::new(std::collections::HashMap::new()),
        metrics: ServerMetrics::default(),
    });
    let mut stream = wire::ClientStream::memory(data.to_vec());
    let _ = protocol::handle_client_stream(&mut stream, runtime, 42);
    stream.into_memory_output()
}

/// Self-contained `pgwire` fuzz entrypoint that creates an isolated in-memory `SimVfs` [`Database`]
/// with a bounded `4 MiB` [`QueryMemoryPool`], seeds a representative table, and runs
/// [`fuzz_pgwire_bytes`] (selecting open vs. password-authenticated and maintenance-gated modes
/// from a 1-byte mode header when prefixed with `0xFE`, or open mode directly on raw wire bytes).
#[doc(hidden)]
pub fn fuzz_pgwire_standalone(data: &[u8]) -> Vec<u8> {
    const MAX_FUZZ_WIRE_BYTES: usize = 256 * 1024;
    if data.is_empty() || data.len() > MAX_FUZZ_WIRE_BYTES {
        return Vec::new();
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
        statement_timeout: Some(Duration::from_millis(50)),
        ..rizzdb::DatabaseConfig::default()
    };
    let Ok(db) = Database::create_with_vfs(vfs, cfg) else {
        return Vec::new();
    };
    db.execute(
        "CREATE TABLE items (id BIGINT PRIMARY KEY, name TEXT, qty BIGINT NOT NULL, price DECIMAL(10, 2))",
    )
    .expect("seed fuzz table");
    db.execute("INSERT INTO items VALUES (1, 'alpha', 10, 12.50), (2, 'beta', 20, 99.95)")
        .expect("seed fuzz rows");
    let out = fuzz_pgwire_bytes(&db, auth, allow_maintenance, wire_bytes);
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

    vec![
        ("pgwire_simple_ssl", simple),
        ("pgwire_extended_portal", ext),
        ("pgwire_auth_maintenance", authed),
        ("pgwire_scram_sha256", scram),
        ("pgwire_cancel_request", cancel),
    ]
}
