//! Standalone PostgreSQL v3.0 wire protocol server with Extended Query (`Parse`/`Bind`/`Describe`/
//! `Execute`/`Close`/`Flush`/`Sync`), authentication, TLS (`rustls`), connection and
//! idle-in-transaction timeouts, gated online `BACKUP`, and an HTTP metrics endpoint.
//!
//! Each client connection owns a `rizzdb_txn::Session`. Disconnecting or hitting the
//! idle-in-transaction timeout rolls back any open transaction and releases its MVCC snapshot pin
//! immediately.

mod protocol;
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

/// Password authentication settings for [`ServerConfig`].
#[derive(Clone, Debug)]
pub struct AuthConfig {
    /// Optional required PostgreSQL username (`None` accepts any username with the right password).
    pub user: Option<String>,
    /// Required cleartext password (verified in constant time).
    pub password: String,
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
    /// Optional password authentication.
    pub auth: Option<AuthConfig>,
    /// Optional TLS configuration (`SSLRequest` -> `'S'`).
    pub tls: Option<TlsConfig>,
    /// Optional idle connection timeout (disconnects inactive clients).
    pub connection_timeout: Option<Duration>,
    /// Optional idle-in-transaction timeout (rolls back stalled transactions to free GC pins).
    pub idle_in_transaction_timeout: Option<Duration>,
    /// Optional HTTP metrics endpoint address (serves `/metrics`, `/metrics.json`, `/healthz`).
    pub metrics_addr: Option<String>,
    /// Optional cap on concurrent client connections (`None` = unlimited).
    pub max_connections: Option<usize>,
    /// Optional cooperative statement timeout for wire queries (`None` inherits `DatabaseConfig::statement_timeout`).
    pub statement_timeout: Option<Duration>,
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
            max_connections: None,
            statement_timeout: None,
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
        std::sync::Mutex<std::collections::HashMap<(u32, u32), Arc<AtomicBool>>>,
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

        let shutdown = Arc::new(AtomicBool::new(false));
        let next_pid = Arc::new(AtomicU32::new(1));
        let runtime = Arc::new(ServerRuntime {
            engine: db.engine_arc(),
            query_pool: db.query_memory_pool().cloned(),
            shutdown: Arc::clone(&shutdown),
            auth: config.auth,
            #[cfg(feature = "tls")]
            tls_config,
            require_tls,
            connection_timeout: config.connection_timeout,
            idle_in_transaction_timeout: config.idle_in_transaction_timeout,
            statement_timeout: config.statement_timeout.or_else(|| db.statement_timeout()),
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
