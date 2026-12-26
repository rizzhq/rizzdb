//! PostgreSQL v3.0 wire transport (`Plain` TCP or `rustls` TLS) and message framing/codecs.

use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::poll_io::{PollOutcome, WakeLatch, poll_socket};
use rizzdb_core::{DataType, Error, Result, Value};
#[cfg(feature = "tls")]
use rizzdb_core::{MemoryClass, MemoryGuard, MemoryManager};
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

const READ_BUF_CAP: usize = 8 * 1024;
const WRITE_BUF_CAP: usize = 16 * 1024;
const READ_CHUNK_CAP: usize = 8 * 1024;

enum Transport {
    Plain(TcpStream),
    #[cfg(feature = "tls")]
    Tls {
        conn: TrackedTlsConn,
        sock: TcpStream,
    },
    Memory {
        input: io::Cursor<Vec<u8>>,
        output: Vec<u8>,
    },
}

impl Read for Transport {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.read(buf),
            #[cfg(feature = "tls")]
            Self::Tls { conn, sock } => {
                // Single-step TLS read: never loops internally over `read_tls` / `write_tls`, so
                // a peer sending fragmented records or 0-byte TLS 1.3 ApplicationData records
                // yields `WouldBlock` after one syscall and lets callers enforce `shutdown` and
                // wall-clock deadlines (`auth_timeout`, `idle_in_transaction_timeout`,
                // `frame_timeout`).
                match conn.reader().read(buf) {
                    Ok(n) => return Ok(n),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                    Err(e) => return Err(e),
                }
                if conn.wants_write() {
                    return match conn.write_tls(sock) {
                        Ok(0) => Err(io::Error::new(
                            io::ErrorKind::WriteZero,
                            "TLS control write returned zero bytes",
                        )),
                        Ok(_) => Err(io::Error::new(
                            io::ErrorKind::WouldBlock,
                            "TLS control record written; re-check deadlines",
                        )),
                        Err(e) => Err(e),
                    };
                }
                if conn.wants_read() {
                    let n = conn.read_tls(sock)?;
                    let state = conn
                        .process_new_packets()
                        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                    if state.plaintext_bytes_to_read() > 0 {
                        return conn.reader().read(buf);
                    }
                    if n == 0 || state.peer_has_closed() {
                        return Ok(0);
                    }
                    return Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "TLS record produced no plaintext yet",
                    ));
                }
                Ok(0)
            }
            Self::Memory { input, .. } => input.read(buf),
        }
    }
}

/// Buffered client transport: plain TCP, `rustls`-encrypted TCP, or in-memory fuzz buffer.
///
/// Pipelined Extended Query requests (`Parse`/`Bind`/`Describe`/`Execute`/`Sync`) are read from
/// an internal read buffer without per-header syscalls, and backend messages (`RowDescription`,
/// `DataRow`s, `CommandComplete`, `ReadyForQuery`) are coalesced in an internal write buffer
/// flushed explicitly at protocol sync points.
// mem-bounded: O(batch) or O(block) bounded scan, decode, or wire buffer
pub(crate) struct ClientStream {
    inner: Transport,
    read_buf: Vec<u8>,
    read_pos: usize,
    read_end: usize,
    write_buf: Vec<u8>,
    shutdown: Option<Arc<AtomicBool>>,
    wake_latch: Option<Arc<WakeLatch>>,
    cancel: Option<Arc<AtomicBool>>,
    statement_deadline: Option<Instant>,
    write_timeout: Duration,
    broken: bool,
}

impl ClientStream {
    pub(crate) fn plain(tcp: TcpStream) -> Self {
        Self {
            inner: Transport::Plain(tcp),
            read_buf: vec![0u8; READ_BUF_CAP],
            read_pos: 0,
            read_end: 0,
            write_buf: Vec::with_capacity(WRITE_BUF_CAP),
            shutdown: None,
            wake_latch: None,
            cancel: None,
            statement_deadline: None,
            write_timeout: Duration::from_secs(30),
            broken: false,
        }
    }

    pub(crate) fn memory(bytes: Vec<u8>) -> Self {
        Self {
            inner: Transport::Memory {
                input: io::Cursor::new(bytes),
                output: Vec::with_capacity(1024),
            },
            read_buf: vec![0u8; READ_BUF_CAP],
            read_pos: 0,
            read_end: 0,
            write_buf: Vec::with_capacity(1024),
            shutdown: None,
            wake_latch: None,
            cancel: None,
            statement_deadline: None,
            write_timeout: Duration::from_secs(30),
            broken: false,
        }
    }

    /// Returns `true` once any outbound write or flush has failed, meaning the wire stream may be
    /// mid-frame and must be closed without emitting further messages (`ADR-0100`).
    pub(crate) fn is_broken(&self) -> bool {
        self.broken
    }

    /// Attaches the server's shutdown broadcast latch so idle and mid-frame reads wake
    /// immediately on shutdown without 100 ms `SO_RCVTIMEO` ticks (`ADR-0110`).
    pub(crate) fn set_wake_latch(&mut self, latch: Arc<WakeLatch>) {
        self.wake_latch = Some(latch);
    }

    /// Configures cooperative write polling so a stalled/wedged peer cannot block server shutdown
    /// or ignore `CancelRequest` for the entire `write_timeout`.
    pub(crate) fn set_write_control(
        &mut self,
        shutdown: Arc<AtomicBool>,
        cancel: Option<Arc<AtomicBool>>,
        write_timeout: Duration,
    ) {
        self.shutdown = Some(shutdown);
        self.cancel = cancel;
        self.write_timeout = write_timeout;
        let tick = write_timeout.min(Duration::from_millis(100));
        match &self.inner {
            Transport::Plain(tcp) => {
                let _ = tcp.set_write_timeout(Some(tick));
            }
            #[cfg(feature = "tls")]
            Transport::Tls { sock, .. } => {
                let _ = sock.set_write_timeout(Some(tick));
            }
            Transport::Memory { .. } => {}
        }
    }

    pub(crate) fn set_cancel_flag(&mut self, cancel: Option<Arc<AtomicBool>>) {
        self.cancel = cancel;
    }

    pub(crate) fn set_statement_deadline(&mut self, deadline: Option<Instant>) {
        self.statement_deadline = deadline;
    }

    /// Waits via `poll` until buffered or socket input is ready, `extra_wake` or `self.wake_latch`
    /// signals, or `deadline` elapses (`ADR-0110`).
    pub(crate) fn poll_readable(
        &mut self,
        extra_wake: Option<&WakeLatch>,
        deadline: Option<Instant>,
    ) -> io::Result<PollOutcome> {
        if self.read_pos < self.read_end {
            return Ok(PollOutcome::Ready);
        }
        let wake_a = self.wake_latch.as_deref();
        match &mut self.inner {
            Transport::Plain(sock) => poll_socket(sock, wake_a, extra_wake, false, deadline),
            #[cfg(feature = "tls")]
            Transport::Tls { conn, sock } => {
                if conn
                    .process_new_packets()
                    .is_ok_and(|st| st.plaintext_bytes_to_read() > 0)
                {
                    return Ok(PollOutcome::Ready);
                }
                poll_socket(sock, wake_a, extra_wake, false, deadline)
            }
            Transport::Memory { .. } => Ok(PollOutcome::Ready),
        }
    }

    pub(crate) fn into_memory_output(mut self) -> Vec<u8> {
        let _ = self.flush();
        match self.inner {
            Transport::Memory { output, .. } => output,
            _ => Vec::new(),
        }
    }

    /// Clones the underlying `TcpStream` (if available) so a long-running query can perform
    /// non-mutating disconnect checks (`ADR-0110`).
    pub(crate) fn try_clone_tcp(&self) -> Option<TcpStream> {
        let tcp = match &self.inner {
            Transport::Plain(s) => s,
            #[cfg(feature = "tls")]
            Transport::Tls { sock, .. } => sock,
            Transport::Memory { .. } => return None,
        };
        tcp.try_clone().ok()
    }

    #[cfg(feature = "tls")]
    pub(crate) fn is_tls(&self) -> bool {
        matches!(self.inner, Transport::Tls { .. })
    }

    #[cfg(not(feature = "tls"))]
    pub(crate) fn is_tls(&self) -> bool {
        false
    }

    #[cfg(feature = "tls")]
    #[allow(clippy::disallowed_methods)]
    pub(crate) fn upgrade_tls(
        mut self,
        tls_cfg: Arc<RustlsServerConfig>,
        memory: Arc<MemoryManager>,
        shutdown: &AtomicBool,
        deadline: Option<Instant>,
        write_timeout: Duration,
    ) -> io::Result<Self> {
        self.flush()?;
        match self.inner {
            Transport::Plain(mut tcp) => {
                let mut conn = TrackedTlsConn::try_new(tls_cfg, memory).map_err(|e| match e {
                    Error::MemoryBudgetExceeded { .. } => {
                        io::Error::new(io::ErrorKind::OutOfMemory, e)
                    }
                    other => io::Error::new(io::ErrorKind::InvalidData, other),
                })?;
                // Single-step TLS handshake: check `shutdown` and `deadline` before every
                // `read_tls` / `write_tls` syscall so slow-drip ClientHello peers cannot keep
                // a connection alive past `auth_timeout` or stall `ServerHandle::shutdown()`.
                let wake = self.wake_latch.as_deref();
                let tick = Duration::from_millis(100);
                let _ = tcp.set_read_timeout(Some(tick));
                let _ = tcp.set_write_timeout(Some(tick));
                while conn.is_handshaking() {
                    if shutdown.load(Ordering::Acquire) {
                        return Err(io::Error::new(
                            io::ErrorKind::ConnectionAborted,
                            "server shutting down during TLS handshake",
                        ));
                    }
                    if deadline.is_some_and(|dl| Instant::now() >= dl) {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "TLS handshake timed out",
                        ));
                    }
                    if conn.wants_write() {
                        match poll_socket(&tcp, wake, None, true, deadline)? {
                            PollOutcome::Woken => {
                                return Err(io::Error::new(
                                    io::ErrorKind::ConnectionAborted,
                                    "server shutting down during TLS handshake",
                                ));
                            }
                            PollOutcome::TimedOut => {
                                return Err(io::Error::new(
                                    io::ErrorKind::TimedOut,
                                    "TLS handshake timed out",
                                ));
                            }
                            PollOutcome::Ready => {}
                        }
                        match conn.write_tls(&mut tcp) {
                            Ok(0) => {
                                return Err(io::Error::new(
                                    io::ErrorKind::WriteZero,
                                    "TLS handshake write returned zero bytes",
                                ));
                            }
                            Ok(_) => continue,
                            Err(e)
                                if matches!(
                                    e.kind(),
                                    io::ErrorKind::WouldBlock
                                        | io::ErrorKind::TimedOut
                                        | io::ErrorKind::Interrupted
                                ) =>
                            {
                                continue;
                            }
                            Err(e) => return Err(e),
                        }
                    }
                    if conn.wants_read() {
                        match poll_socket(&tcp, wake, None, false, deadline)? {
                            PollOutcome::Woken => {
                                return Err(io::Error::new(
                                    io::ErrorKind::ConnectionAborted,
                                    "server shutting down during TLS handshake",
                                ));
                            }
                            PollOutcome::TimedOut => {
                                return Err(io::Error::new(
                                    io::ErrorKind::TimedOut,
                                    "TLS handshake timed out",
                                ));
                            }
                            PollOutcome::Ready => {}
                        }
                        match conn.read_tls(&mut tcp) {
                            Ok(0) => {
                                return Err(io::Error::new(
                                    io::ErrorKind::UnexpectedEof,
                                    "client disconnected during TLS handshake",
                                ));
                            }
                            Ok(_) => {
                                conn.process_new_packets()
                                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                            }
                            Err(e)
                                if matches!(
                                    e.kind(),
                                    io::ErrorKind::WouldBlock
                                        | io::ErrorKind::TimedOut
                                        | io::ErrorKind::Interrupted
                                ) =>
                            {
                                continue;
                            }
                            Err(e) => return Err(e),
                        }
                    }
                }
                while conn.wants_write() {
                    if shutdown.load(Ordering::Acquire) {
                        return Err(io::Error::new(
                            io::ErrorKind::ConnectionAborted,
                            "server shutting down during TLS handshake",
                        ));
                    }
                    if deadline.is_some_and(|dl| Instant::now() >= dl) {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "TLS handshake timed out",
                        ));
                    }
                    match poll_socket(&tcp, wake, None, true, deadline)? {
                        PollOutcome::Woken => {
                            return Err(io::Error::new(
                                io::ErrorKind::ConnectionAborted,
                                "server shutting down during TLS handshake",
                            ));
                        }
                        PollOutcome::TimedOut => {
                            return Err(io::Error::new(
                                io::ErrorKind::TimedOut,
                                "TLS handshake timed out",
                            ));
                        }
                        PollOutcome::Ready => {}
                    }
                    match conn.write_tls(&mut tcp) {
                        Ok(0) => {
                            return Err(io::Error::new(
                                io::ErrorKind::WriteZero,
                                "TLS handshake flush returned zero bytes",
                            ));
                        }
                        Ok(_) => {}
                        Err(e)
                            if matches!(
                                e.kind(),
                                io::ErrorKind::WouldBlock
                                    | io::ErrorKind::TimedOut
                                    | io::ErrorKind::Interrupted
                            ) =>
                        {
                            continue;
                        }
                        Err(e) => return Err(e),
                    }
                }
                let _ = tcp.set_read_timeout(Some(tick));
                let post_write_timeout = if self.shutdown.is_some() {
                    write_timeout.min(tick)
                } else {
                    write_timeout
                };
                let _ = tcp.set_write_timeout(Some(post_write_timeout));
                Ok(Self {
                    inner: Transport::Tls { conn, sock: tcp },
                    read_buf: self.read_buf,
                    read_pos: 0,
                    read_end: 0,
                    write_buf: self.write_buf,
                    shutdown: self.shutdown,
                    wake_latch: self.wake_latch,
                    cancel: self.cancel,
                    statement_deadline: self.statement_deadline,
                    write_timeout,
                    broken: false,
                })
            }
            Transport::Tls { .. } => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "connection is already using TLS",
            )),
            Transport::Memory { .. } => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "TLS upgrade is unavailable on in-memory transport",
            )),
        }
    }

    #[allow(clippy::disallowed_methods)]
    fn check_write_abort(&self, deadline: Instant, kind_label: &str) -> io::Result<()> {
        if self
            .shutdown
            .as_ref()
            .is_some_and(|s| s.load(Ordering::Acquire))
        {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "server shutting down",
            ));
        }
        if self
            .cancel
            .as_ref()
            .is_some_and(|c| c.load(Ordering::Acquire))
        {
            // Never return `ErrorKind::Interrupted` here: `std::io::Write::write_all` silently
            // retries `Interrupted`, which would desynchronize framing after a partial flush
            // (`ADR-0100`).
            return Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                format!("statement cancelled during {kind_label}"),
            ));
        }
        let now = Instant::now();
        if let Some(stmt_dl) = self.statement_deadline
            && now >= stmt_dl
        {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("statement timeout exceeded during {kind_label}"),
            ));
        }
        if now >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("socket {kind_label} timed out"),
            ));
        }
        Ok(())
    }

    #[allow(clippy::disallowed_methods)]
    fn check_shutdown_or_socket_timeout(
        &self,
        socket_deadline: Instant,
        kind_label: &str,
    ) -> io::Result<()> {
        if self
            .shutdown
            .as_ref()
            .is_some_and(|s| s.load(Ordering::Acquire))
        {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "server shutting down",
            ));
        }
        if Instant::now() >= socket_deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("socket {kind_label} timed out"),
            ));
        }
        Ok(())
    }

    #[allow(clippy::disallowed_methods)]
    fn write_all_checked(&mut self, buf: &[u8]) -> io::Result<()> {
        let res = self.write_all_checked_inner(buf);
        if res.is_err() {
            // Once a write fails (potentially mid-frame), poison the stream so no subsequent
            // `ErrorResponse` or `ReadyForQuery` can be stitched onto a half-flushed frame
            // (`ADR-0100`).
            self.broken = true;
        }
        res
    }

    #[allow(clippy::disallowed_methods)]
    fn write_all_checked_inner(&mut self, mut buf: &[u8]) -> io::Result<()> {
        if let Transport::Memory { output, .. } = &mut self.inner {
            return output.write_all(buf);
        }
        let socket_deadline = Instant::now() + self.write_timeout;
        let mut abort_deadline = socket_deadline;
        if let Some(stmt_dl) = self.statement_deadline {
            abort_deadline = abort_deadline.min(stmt_dl);
        }
        while !buf.is_empty() {
            // Only shutdown and the socket write timeout abort an actively draining write;
            // statement timeout and user cancel are checked cleanly at DataRow frame boundaries
            // while the client keeps reading, and inside the socket-blocked (`WouldBlock` /
            // `TimedOut`) branch below if a client stalls.
            self.check_shutdown_or_socket_timeout(socket_deadline, "write")?;
            match &mut self.inner {
                Transport::Plain(sock) => match sock.write(buf) {
                    Ok(0) => {
                        return Err(io::Error::new(
                            io::ErrorKind::WriteZero,
                            "failed to write whole buffer",
                        ));
                    }
                    Ok(n) => buf = &buf[n..],
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::WouldBlock
                                | io::ErrorKind::TimedOut
                                | io::ErrorKind::Interrupted
                        ) =>
                    {
                        self.check_write_abort(abort_deadline, "write")?;
                        continue;
                    }
                    Err(e) => return Err(e),
                },
                #[cfg(feature = "tls")]
                Transport::Tls { conn, sock } => {
                    // Drain any pending TLS ciphertext one syscall at a time before buffering
                    // additional plaintext so outbound TLS memory stays bounded and every stalled
                    // syscall re-checks `shutdown`, `cancel`, and `deadline`.
                    if conn.wants_write() {
                        match conn.write_tls(sock) {
                            Ok(0) => {
                                return Err(io::Error::new(
                                    io::ErrorKind::WriteZero,
                                    "failed to write TLS ciphertext",
                                ));
                            }
                            Ok(_) => continue,
                            Err(e)
                                if matches!(
                                    e.kind(),
                                    io::ErrorKind::WouldBlock
                                        | io::ErrorKind::TimedOut
                                        | io::ErrorKind::Interrupted
                                ) =>
                            {
                                self.check_write_abort(abort_deadline, "write")?;
                                continue;
                            }
                            Err(e) => return Err(e),
                        }
                    }
                    let n = conn.writer().write(buf)?;
                    if n == 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::WriteZero,
                            "failed to encrypt whole buffer",
                        ));
                    }
                    buf = &buf[n..];
                }
                Transport::Memory { .. } => unreachable!("handled above"),
            }
        }
        Ok(())
    }

    #[allow(clippy::disallowed_methods)]
    fn flush_inner_checked(&mut self) -> io::Result<()> {
        let res = self.flush_inner_checked_body();
        if res.is_err() {
            self.broken = true;
        }
        res
    }

    #[allow(clippy::disallowed_methods)]
    fn flush_inner_checked_body(&mut self) -> io::Result<()> {
        if let Transport::Memory { output, .. } = &mut self.inner {
            return output.flush();
        }
        let socket_deadline = Instant::now() + self.write_timeout;
        let mut abort_deadline = socket_deadline;
        if let Some(stmt_dl) = self.statement_deadline {
            abort_deadline = abort_deadline.min(stmt_dl);
        }
        loop {
            self.check_shutdown_or_socket_timeout(socket_deadline, "flush")?;
            match &mut self.inner {
                Transport::Plain(sock) => match sock.flush() {
                    Ok(()) => return Ok(()),
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::WouldBlock
                                | io::ErrorKind::TimedOut
                                | io::ErrorKind::Interrupted
                        ) =>
                    {
                        self.check_write_abort(abort_deadline, "flush")?;
                        continue;
                    }
                    Err(e) => return Err(e),
                },
                #[cfg(feature = "tls")]
                Transport::Tls { conn, sock } => {
                    if !conn.wants_write() {
                        match sock.flush() {
                            Ok(()) => return Ok(()),
                            Err(e)
                                if matches!(
                                    e.kind(),
                                    io::ErrorKind::WouldBlock
                                        | io::ErrorKind::TimedOut
                                        | io::ErrorKind::Interrupted
                                ) =>
                            {
                                self.check_write_abort(abort_deadline, "flush")?;
                                continue;
                            }
                            Err(e) => return Err(e),
                        }
                    }
                    match conn.write_tls(sock) {
                        Ok(0) => {
                            return Err(io::Error::new(
                                io::ErrorKind::WriteZero,
                                "failed to flush TLS ciphertext",
                            ));
                        }
                        Ok(_) => continue,
                        Err(e)
                            if matches!(
                                e.kind(),
                                io::ErrorKind::WouldBlock
                                    | io::ErrorKind::TimedOut
                                    | io::ErrorKind::Interrupted
                            ) =>
                        {
                            self.check_write_abort(abort_deadline, "flush")?;
                            continue;
                        }
                        Err(e) => return Err(e),
                    }
                }
                Transport::Memory { .. } => unreachable!("handled above"),
            }
        }
    }
}

impl Read for ClientStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.read_pos < self.read_end {
            let avail = self.read_end - self.read_pos;
            let take = avail.min(buf.len());
            buf[..take].copy_from_slice(&self.read_buf[self.read_pos..self.read_pos + take]);
            self.read_pos += take;
            return Ok(take);
        }
        if buf.len() >= self.read_buf.len() {
            return self.inner.read(buf);
        }
        let n = self.inner.read(&mut self.read_buf)?;
        if n == 0 {
            return Ok(0);
        }
        let take = n.min(buf.len());
        buf[..take].copy_from_slice(&self.read_buf[..take]);
        self.read_pos = take;
        self.read_end = n;
        Ok(take)
    }
}

impl Write for ClientStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.broken {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "connection stream poisoned after failed write",
            ));
        }
        if self.write_buf.len() + buf.len() > WRITE_BUF_CAP && !self.write_buf.is_empty() {
            let pending = std::mem::take(&mut self.write_buf);
            let res = self.write_all_checked(&pending);
            self.write_buf = pending;
            self.write_buf.clear();
            res?;
        }
        if buf.len() >= WRITE_BUF_CAP {
            self.write_all_checked(buf)?;
            return Ok(buf.len());
        }
        self.write_buf.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.broken {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "connection stream poisoned after failed write",
            ));
        }
        if !self.write_buf.is_empty() {
            let pending = std::mem::take(&mut self.write_buf);
            let res = self.write_all_checked(&pending);
            self.write_buf = pending;
            self.write_buf.clear();
            res?;
        }
        self.flush_inner_checked()
    }
}

/// Outcome of reading a startup packet on a newly accepted connection.
pub(crate) enum StartupPacket {
    SslRequest,
    GssEncRequest,
    CancelRequest { pid: u32, secret_key: u32 },
    Startup { params: Vec<(String, String)> },
    InvalidEncoding(String),
    Closed,
}

/// Parses the body (everything after the 4-byte length prefix) of a startup/SSL/GSS/Cancel packet.
/// Shared between the non-blocking pre-auth reactor and blocking/TLS post-upgrade reads (`ADR-0110`).
pub(crate) fn parse_startup_packet_body(rest: &[u8]) -> StartupPacket {
    if rest.len() < 4 {
        return StartupPacket::Closed;
    }
    let code = i32::from_be_bytes([rest[0], rest[1], rest[2], rest[3]]);
    if code == PG_SSL_REQUEST {
        return StartupPacket::SslRequest;
    }
    if code == PG_GSSENC_REQUEST {
        return StartupPacket::GssEncRequest;
    }
    if code == PG_CANCEL_REQUEST {
        if rest.len() >= 12 {
            let pid = u32::from_be_bytes([rest[4], rest[5], rest[6], rest[7]]);
            let secret_key = u32::from_be_bytes([rest[8], rest[9], rest[10], rest[11]]);
            return StartupPacket::CancelRequest { pid, secret_key };
        }
        return StartupPacket::Closed;
    }
    if code != PG_PROTOCOL_V3 {
        return StartupPacket::Closed;
    }
    let mut params = Vec::new();
    let mut i = 4;
    while i < rest.len() && rest[i] != 0 {
        let Some(k_end) = rest[i..].iter().position(|&b| b == 0) else {
            break;
        };
        let Ok(key) = std::str::from_utf8(&rest[i..i + k_end]) else {
            return StartupPacket::InvalidEncoding(
                "invalid byte sequence for encoding \"UTF8\" in startup parameter name".to_owned(),
            );
        };
        let key = key.to_owned();
        i += k_end + 1;
        let Some(v_end) = rest[i..].iter().position(|&b| b == 0) else {
            break;
        };
        let Ok(val) = std::str::from_utf8(&rest[i..i + v_end]) else {
            return StartupPacket::InvalidEncoding(
                "invalid byte sequence for encoding \"UTF8\" in startup parameter value".to_owned(),
            );
        };
        let val = val.to_owned();
        i += v_end + 1;
        params.push((key, val));
    }
    StartupPacket::Startup { params }
}

/// Reads the next startup packet, waiting via `poll_readable` and capping pre-auth payload
/// allocation to [`MAX_STARTUP_MESSAGE_LEN`].
// Network socket deadline sits outside the deterministic engine core (ADR-0011).
#[allow(clippy::disallowed_methods)]
pub(crate) fn read_startup_packet(
    stream: &mut ClientStream,
    shutdown: &AtomicBool,
    deadline: Option<Instant>,
) -> io::Result<StartupPacket> {
    let mut len_buf = [0u8; 4];
    match read_exact_polling(stream, &mut len_buf, shutdown, deadline) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::TimedOut => return Err(e),
        Err(_) => return Ok(StartupPacket::Closed),
    }
    let len = i32::from_be_bytes(len_buf);
    if len < 8 || (len as usize) > MAX_STARTUP_MESSAGE_LEN {
        return Ok(StartupPacket::Closed);
    }
    let body_len = (len as usize) - 4;
    let mut rest = rizzdb_core::TrackedBuf::new_query(rizzdb_core::ctx::SharedResources::default());
    read_incremental_tracked_polling(stream, body_len, &mut rest, shutdown, deadline)?
        .map_err(|err| io::Error::new(io::ErrorKind::OutOfMemory, err.to_string()))?;
    Ok(parse_startup_packet_body(&rest))
}

/// Reads `buf.len()` bytes using event-driven `poll_readable` so reads wake immediately on data,
/// exact `deadline`, or shutdown without 100 ms busy-polling (`ADR-0110`).
// Network socket deadline sits outside the deterministic engine core (ADR-0011).
#[allow(clippy::disallowed_methods)]
pub(crate) fn read_exact_polling(
    stream: &mut ClientStream,
    buf: &mut [u8],
    shutdown: &AtomicBool,
    deadline: Option<Instant>,
) -> io::Result<()> {
    let mut filled = 0;
    while filled < buf.len() {
        if shutdown.load(Ordering::Acquire) {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "server shutting down",
            ));
        }
        if let Some(d) = deadline
            && Instant::now() >= d
        {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "read timeout"));
        }
        match stream.poll_readable(None, deadline)? {
            PollOutcome::Woken => {
                if shutdown.load(Ordering::Acquire) {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "server shutting down",
                    ));
                }
                continue;
            }
            PollOutcome::TimedOut => {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "read timeout"));
            }
            PollOutcome::Ready => {}
        }
        match stream.read(&mut buf[filled..]) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "client disconnected",
                ));
            }
            Ok(n) => filled += n,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Reads `total_len` bytes incrementally into a [`rizzdb_core::TrackedBuf`] in bounded chunks
/// (`<= READ_CHUNK_CAP`) so a peer advertising a large frame and disconnecting cannot trigger a
/// giant upfront allocation, growth never overshoots `total_len`, and a concurrent budget breach
/// drains remaining bytes cleanly.
#[allow(clippy::disallowed_methods)]
fn read_incremental_tracked_polling(
    stream: &mut ClientStream,
    total_len: usize,
    out: &mut rizzdb_core::TrackedBuf,
    shutdown: &AtomicBool,
    deadline: Option<Instant>,
) -> io::Result<std::result::Result<(), Error>> {
    if let Err(err) = out.try_reserve_exact(total_len.min(READ_CHUNK_CAP)) {
        drain_exact_polling(stream, total_len, shutdown, deadline)?;
        return Ok(Err(err));
    }
    let mut chunk = [0u8; READ_CHUNK_CAP];
    let mut read_so_far = 0usize;
    while read_so_far < total_len {
        let want = (total_len - read_so_far).min(READ_CHUNK_CAP);
        read_exact_polling(stream, &mut chunk[..want], shutdown, deadline)?;
        read_so_far += want;
        let needed = out.len().saturating_add(want);
        if out.capacity() < needed {
            // Double amortized capacity up to `total_len` using `try_reserve_exact` so frames that
            // fit the pool never spuriously fail from 2x power-of-two overshoot.
            let target = out.capacity().saturating_mul(2).max(needed).min(total_len);
            if let Err(err) = out.try_reserve_exact(target.saturating_sub(out.len())) {
                let remaining = total_len - read_so_far;
                if remaining > 0 {
                    drain_exact_polling(stream, remaining, shutdown, deadline)?;
                }
                return Ok(Err(err));
            }
        }
        if let Err(err) = out.try_extend_from_slice(&chunk[..want]) {
            let remaining = total_len - read_so_far;
            if remaining > 0 {
                drain_exact_polling(stream, remaining, shutdown, deadline)?;
            }
            return Ok(Err(err));
        }
    }
    Ok(Ok(()))
}

/// Threshold above which incoming wire frame bodies charge the shared `QueryMemoryPool`
/// (`ADR-0111`).
const METERED_FRAME_MIN_BYTES: usize = 64 * 1024;

/// A decoded wire message whose `body` is a [`rizzdb_core::TrackedBuf`] automatically charging its
/// live heap capacity to `QueryMemoryPool` when `>= METERED_FRAME_MIN_BYTES` (`ADR-0111`,
/// `ADR-0113`).
pub(crate) struct WireFrame {
    pub(crate) tag: u8,
    pub(crate) body: rizzdb_core::TrackedBuf,
    /// Populated when the frame's body exceeded `QueryMemoryPool` and was drained into a fixed
    /// stack buffer without retaining heap memory.
    pub(crate) oom: Option<Error>,
}

/// Drains `total_len` bytes from `stream` into a fixed stack buffer without heap allocation so
/// wire framing remains synchronized after rejecting an oversized/OOM message (`ADR-0111`).
#[allow(clippy::disallowed_methods)]
fn drain_exact_polling(
    stream: &mut ClientStream,
    mut remaining: usize,
    shutdown: &AtomicBool,
    deadline: Option<Instant>,
) -> io::Result<()> {
    let mut scratch = [0u8; READ_CHUNK_CAP];
    while remaining > 0 {
        let want = remaining.min(READ_CHUNK_CAP);
        read_exact_polling(stream, &mut scratch[..want], shutdown, deadline)?;
        remaining -= want;
    }
    Ok(())
}

/// Reads a single regular frontend message `(tag, body)`, waiting via `poll_readable` until
/// socket input, `extra_wake` (drain latch when idle), shutdown, or `idle_deadline`.
///
/// Returns `Ok(None)` when `idle_deadline` expires or a wake latch fires before any byte of the
/// frame arrives. Once the tag byte arrives, the remaining header and body must complete before
/// `body_timeout` and must not exceed `max_len` (`ADR-0110`).
#[allow(clippy::disallowed_methods)]
pub(crate) fn try_read_message_poll(
    stream: &mut ClientStream,
    shutdown: &AtomicBool,
    extra_wake: Option<&WakeLatch>,
    idle_deadline: Option<Instant>,
    max_len: usize,
    body_timeout: Duration,
) -> io::Result<Option<(u8, Vec<u8>)>> {
    let Some(frame) = try_read_message_metered(
        stream,
        shutdown,
        extra_wake,
        idle_deadline,
        max_len,
        body_timeout,
        None,
    )?
    else {
        return Ok(None);
    };
    Ok(Some((frame.tag, frame.body.as_slice().to_vec())))
}

/// Reads and discards a single regular frontend message `(tag, body)` into a fixed stack buffer
/// without heap allocation, returning its message tag byte (`ADR-0111`).
#[allow(clippy::disallowed_methods)]
pub(crate) fn try_drain_message_poll(
    stream: &mut ClientStream,
    shutdown: &AtomicBool,
    extra_wake: Option<&WakeLatch>,
    idle_deadline: Option<Instant>,
    max_len: usize,
    body_timeout: Duration,
) -> io::Result<Option<u8>> {
    match stream.poll_readable(extra_wake, idle_deadline)? {
        PollOutcome::Woken | PollOutcome::TimedOut => return Ok(None),
        PollOutcome::Ready => {}
    }
    let mut tag = [0u8; 1];
    match stream.read(&mut tag) {
        Ok(0) => {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "client disconnected",
            ));
        }
        Ok(_) => {}
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
            ) =>
        {
            return Ok(None);
        }
        Err(e) => return Err(e),
    }
    let body_deadline = Some(Instant::now() + body_timeout);
    let mut len_buf = [0u8; 4];
    read_exact_polling(stream, &mut len_buf, shutdown, body_deadline)?;
    let len = i32::from_be_bytes(len_buf);
    if len < 4 || (len as usize) > max_len {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid PostgreSQL message length {len} (max {max_len})"),
        ));
    }
    let body_len = (len as usize) - 4;
    drain_exact_polling(stream, body_len, shutdown, body_deadline)?;
    Ok(Some(tag[0]))
}

/// Like [`try_read_message_poll`], but reserves `body_len` from `query_pool` before reading
/// frames of at least [`METERED_FRAME_MIN_BYTES`] so concurrent large frames cannot bypass the
/// shared query memory budget (`ADR-0111`).
#[allow(clippy::disallowed_methods)]
pub(crate) fn try_read_message_metered(
    stream: &mut ClientStream,
    shutdown: &AtomicBool,
    extra_wake: Option<&WakeLatch>,
    idle_deadline: Option<Instant>,
    max_len: usize,
    body_timeout: Duration,
    query_pool: Option<&Arc<rizzdb_query::QueryMemoryPool>>,
) -> io::Result<Option<WireFrame>> {
    match stream.poll_readable(extra_wake, idle_deadline)? {
        PollOutcome::Woken | PollOutcome::TimedOut => return Ok(None),
        PollOutcome::Ready => {}
    }
    let mut tag = [0u8; 1];
    match stream.read(&mut tag) {
        Ok(0) => {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "client disconnected",
            ));
        }
        Ok(_) => {}
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
            ) =>
        {
            return Ok(None);
        }
        Err(e) => return Err(e),
    }
    let body_deadline = Some(Instant::now() + body_timeout);
    let mut len_buf = [0u8; 4];
    read_exact_polling(stream, &mut len_buf, shutdown, body_deadline)?;
    let len = i32::from_be_bytes(len_buf);
    if len < 4 || (len as usize) > max_len {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid PostgreSQL message length {len} (max {max_len})"),
        ));
    }
    let body_len = (len as usize) - 4;
    let empty_buf =
        || rizzdb_core::TrackedBuf::new_query(rizzdb_core::ctx::SharedResources::default());
    let body_res = if body_len >= METERED_FRAME_MIN_BYTES
        && let Some(pool) = query_pool
    {
        let res = pool.shared_resources();
        // Fast-fail upfront before reading chunks if the advertised body cannot fit in the pool.
        if let Some(rem) = res.get().remaining_bytes()
            && body_len > rem
        {
            drain_exact_polling(stream, body_len, shutdown, body_deadline)?;
            return Ok(Some(WireFrame {
                tag: tag[0],
                body: empty_buf(),
                oom: Some(Error::MemoryBudgetExceeded {
                    used: pool.used().saturating_add(body_len),
                    budget: pool.limit(),
                }),
            }));
        }
        res
    } else {
        rizzdb_core::ctx::SharedResources::default()
    };
    let mut body = rizzdb_core::TrackedBuf::new_query(body_res);
    if let Err(err) =
        read_incremental_tracked_polling(stream, body_len, &mut body, shutdown, body_deadline)?
    {
        drop(body);
        return Ok(Some(WireFrame {
            tag: tag[0],
            body: empty_buf(),
            oom: Some(err),
        }));
    }
    Ok(Some(WireFrame {
        tag: tag[0],
        body,
        oom: None,
    }))
}

/// Reads a NUL-terminated UTF-8 string starting at `offset`, advancing `offset` past the NUL.
/// Rejects invalid UTF-8 with [`Error::InvalidEncoding`] (SQLSTATE `22021`, `ADR-0100`).
pub(crate) fn read_cstr(buf: &[u8], offset: &mut usize) -> Result<String> {
    let start = *offset;
    let rel = buf
        .get(start..)
        .and_then(|s| s.iter().position(|&b| b == 0))
        .ok_or_else(|| Error::InvalidQuery {
            message: "unterminated wire string".to_owned(),
        })?;
    let s = std::str::from_utf8(&buf[start..start + rel])
        .map_err(|e| Error::InvalidEncoding {
            message: format!("invalid byte sequence for encoding \"UTF8\": {e}"),
        })?
        .to_owned();
    *offset = start + rel + 1;
    Ok(s)
}

pub(crate) fn read_i16(buf: &[u8], offset: &mut usize) -> Result<i16> {
    let end = *offset + 2;
    let slice = buf.get(*offset..end).ok_or_else(|| Error::InvalidQuery {
        message: "truncated wire i16".to_owned(),
    })?;
    *offset = end;
    Ok(i16::from_be_bytes([slice[0], slice[1]]))
}

pub(crate) fn read_i32(buf: &[u8], offset: &mut usize) -> Result<i32> {
    let end = *offset + 4;
    let slice = buf.get(*offset..end).ok_or_else(|| Error::InvalidQuery {
        message: "truncated wire i32".to_owned(),
    })?;
    *offset = end;
    Ok(i32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

/// Decodes a bound parameter from PostgreSQL text (`format == 0`) or binary (`format == 1`) wire
/// representation into a RizzDB [`Value`].
pub(crate) fn decode_param(
    raw: Option<&[u8]>,
    format: i16,
    declared_oid: i32,
    inferred_ty: Option<DataType>,
) -> Result<Value> {
    let Some(bytes) = raw else {
        return Ok(Value::Null);
    };
    if format == 1 {
        return decode_binary_param(bytes, declared_oid, inferred_ty);
    }
    if format != 0 {
        return Err(Error::InvalidQuery {
            message: format!("unsupported parameter format code {format}"),
        });
    }
    decode_text_param(bytes, declared_oid, inferred_ty)
}

fn decode_binary_param(
    bytes: &[u8],
    declared_oid: i32,
    inferred_ty: Option<DataType>,
) -> Result<Value> {
    if declared_oid == 1186 {
        if bytes.len() != 16 {
            return Err(Error::InvalidValue {
                message: format!("invalid binary interval length {}", bytes.len()),
            });
        }
        let micros = i64::from_be_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]);
        let days = i32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
        let months = i32::from_be_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]);
        if months != 0 {
            return Err(Error::InvalidValue {
                message: "month-based interval parameters are not supported".to_owned(),
            });
        }
        let secs = micros / 1_000_000;
        let rem_us = (micros % 1_000_000).unsigned_abs();
        let text = if rem_us == 0 {
            format!("{days} days {secs} seconds")
        } else {
            let sign = if micros < 0 && secs == 0 { "-" } else { "" };
            format!("{days} days {sign}{secs}.{rem_us:06} seconds")
        };
        return Ok(Value::text(&text));
    }
    if let Some(res) = DataType::decode_pg_binary_oid(declared_oid, bytes) {
        return res;
    }
    match inferred_ty {
        Some(dt) => dt.decode_pg_binary(bytes),
        None => {
            if bytes.contains(&0) {
                return Err(Error::InvalidEncoding {
                    message: "invalid byte sequence for encoding \"UTF8\": 0x00".to_owned(),
                });
            }
            let s = std::str::from_utf8(bytes).map_err(|e| Error::InvalidEncoding {
                message: format!("invalid byte sequence for encoding \"UTF8\": {e}"),
            })?;
            Ok(Value::text(s))
        }
    }
}

fn decode_text_param(
    bytes: &[u8],
    declared_oid: i32,
    inferred_ty: Option<DataType>,
) -> Result<Value> {
    if bytes.contains(&0) {
        return Err(Error::InvalidEncoding {
            message: "invalid byte sequence for encoding \"UTF8\": 0x00".to_owned(),
        });
    }
    let text = std::str::from_utf8(bytes).map_err(|e| Error::InvalidEncoding {
        message: format!("invalid byte sequence for encoding \"UTF8\": {e}"),
    })?;
    let parse_bool = |s: &str| match s.to_ascii_lowercase().as_str() {
        "t" | "true" | "1" | "on" | "y" | "yes" => Ok(Value::Bool(true)),
        "f" | "false" | "0" | "off" | "n" | "no" => Ok(Value::Bool(false)),
        _ => Err(Error::InvalidValue {
            message: format!("{s:?} is not a valid Bool"),
        }),
    };
    match inferred_ty {
        Some(DataType::Bool) => parse_bool(text),
        Some(dt) => dt.parse_pg_text_param(text),
        None if declared_oid == 16 => parse_bool(text),
        None => match DataType::decode_pg_text_oid(declared_oid, text) {
            Some(res) => res,
            None => Ok(Value::text(text)),
        },
    }
}

/// Effective wire format code sent in `RowDescription` for column type `dt` given requested
/// format `req`.
pub(crate) fn effective_result_format(dt: DataType, req: i16) -> i16 {
    if req == 1 && dt.pg_supports_binary() {
        1
    } else {
        0
    }
}

/// Formats a wire message tag byte safely for diagnostics without ever emitting raw control
/// characters or NUL bytes (`ADR-0100`).
pub(crate) fn format_wire_tag(tag: u8) -> String {
    if tag.is_ascii_graphic() {
        format!("'{}' (0x{tag:02x})", tag as char)
    } else {
        format!("0x{tag:02x}")
    }
}

/// Appends `s` as a NUL-terminated wire cstring, replacing any embedded NUL bytes with spaces so
/// a backend frame can never split a field mid-message (`ADR-0100`).
fn push_cstr_sanitized(buf: &mut Vec<u8>, s: &str) {
    let bytes = s.as_bytes();
    if bytes.contains(&0) {
        buf.extend(bytes.iter().map(|&b| if b == 0 { b' ' } else { b }));
    } else {
        buf.extend_from_slice(bytes);
    }
    buf.push(0);
}

/// Writes one complete PostgreSQL v3 message (`tag`, 4-byte length, `payload`) in a single
/// `write_all` call so a transport error cannot split the 5-byte header from the body (`ADR-0100`).
pub(crate) fn write_msg(stream: &mut impl Write, tag: u8, payload: &[u8]) -> io::Result<()> {
    let len = payload
        .len()
        .checked_add(4)
        .and_then(|n| i32::try_from(n).ok())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "wire message payload exceeds pgwire i32 length limit",
            )
        })?;
    let total = 5 + payload.len();
    if total <= 512 {
        let mut stack = [0u8; 512];
        stack[0] = tag;
        stack[1..5].copy_from_slice(&len.to_be_bytes());
        stack[5..total].copy_from_slice(payload);
        stream.write_all(&stack[..total])
    } else {
        // Write the 5-byte header and payload directly without allocating an unmetered copy.
        // `ClientStream` poisons itself on any failed write (`ADR-0100`), so a partial frame
        // cannot be followed by further messages on the connection.
        let mut hdr = [0u8; 5];
        hdr[0] = tag;
        hdr[1..5].copy_from_slice(&len.to_be_bytes());
        stream.write_all(&hdr)?;
        stream.write_all(payload)
    }
}

pub(crate) fn write_auth_ok(stream: &mut impl Write) -> io::Result<()> {
    write_msg(stream, b'R', &0_i32.to_be_bytes())
}

pub(crate) fn write_auth_cleartext(stream: &mut impl Write) -> io::Result<()> {
    write_msg(stream, b'R', &3_i32.to_be_bytes())
}

pub(crate) fn write_auth_sasl(stream: &mut impl Write, mechanisms: &[&str]) -> io::Result<()> {
    let mut buf = Vec::with_capacity(32);
    buf.extend_from_slice(&10_i32.to_be_bytes());
    for mech in mechanisms {
        push_cstr_sanitized(&mut buf, mech);
    }
    buf.push(0);
    write_msg(stream, b'R', &buf)
}

pub(crate) fn write_auth_sasl_continue(stream: &mut impl Write, data: &[u8]) -> io::Result<()> {
    let mut buf = Vec::with_capacity(4 + data.len());
    buf.extend_from_slice(&11_i32.to_be_bytes());
    buf.extend_from_slice(data);
    write_msg(stream, b'R', &buf)
}

pub(crate) fn write_auth_sasl_final(stream: &mut impl Write, data: &[u8]) -> io::Result<()> {
    let mut buf = Vec::with_capacity(4 + data.len());
    buf.extend_from_slice(&12_i32.to_be_bytes());
    buf.extend_from_slice(data);
    write_msg(stream, b'R', &buf)
}

pub(crate) fn write_param_status(
    stream: &mut impl Write,
    key: &str,
    value: &str,
) -> io::Result<()> {
    let mut buf = Vec::with_capacity(key.len() + value.len() + 2);
    push_cstr_sanitized(&mut buf, key);
    push_cstr_sanitized(&mut buf, value);
    write_msg(stream, b'S', &buf)
}

pub(crate) fn write_backend_key(stream: &mut impl Write, pid: u32, secret: u32) -> io::Result<()> {
    let mut key_data = [0u8; 8];
    key_data[0..4].copy_from_slice(&pid.to_be_bytes());
    key_data[4..8].copy_from_slice(&secret.to_be_bytes());
    write_msg(stream, b'K', &key_data)
}

pub(crate) fn write_ready(stream: &mut impl Write, status: u8) -> io::Result<()> {
    write_msg(stream, b'Z', &[status])
}

pub(crate) fn write_empty_query(stream: &mut impl Write) -> io::Result<()> {
    write_msg(stream, b'I', &[])
}

pub(crate) fn write_parse_complete(stream: &mut impl Write) -> io::Result<()> {
    write_msg(stream, b'1', &[])
}

pub(crate) fn write_bind_complete(stream: &mut impl Write) -> io::Result<()> {
    write_msg(stream, b'2', &[])
}

pub(crate) fn write_close_complete(stream: &mut impl Write) -> io::Result<()> {
    write_msg(stream, b'3', &[])
}

pub(crate) fn write_no_data(stream: &mut impl Write) -> io::Result<()> {
    write_msg(stream, b'n', &[])
}

pub(crate) fn write_portal_suspended(stream: &mut impl Write) -> io::Result<()> {
    write_msg(stream, b's', &[])
}

pub(crate) fn write_copy_in_response(stream: &mut impl Write, num_cols: usize) -> io::Result<()> {
    let count = i16::try_from(num_cols).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("COPY column count {num_cols} exceeds wire limit"),
        )
    })?;
    let mut buf = Vec::with_capacity((3 + 2 * num_cols).min(4096));
    buf.push(0u8); // overall format: 0 = text
    buf.extend_from_slice(&count.to_be_bytes());
    for _ in 0..num_cols {
        buf.extend_from_slice(&0_i16.to_be_bytes()); // text format per column
    }
    write_msg(stream, b'G', &buf)
}

pub(crate) fn write_copy_out_response(stream: &mut impl Write, num_cols: usize) -> io::Result<()> {
    let count = i16::try_from(num_cols).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("COPY column count {num_cols} exceeds wire limit"),
        )
    })?;
    let mut buf = Vec::with_capacity((3 + 2 * num_cols).min(4096));
    buf.push(0u8); // overall format: 0 = text
    buf.extend_from_slice(&count.to_be_bytes());
    for _ in 0..num_cols {
        buf.extend_from_slice(&0_i16.to_be_bytes()); // text format per column
    }
    write_msg(stream, b'H', &buf)
}

pub(crate) fn write_copy_data(stream: &mut impl Write, data: &[u8]) -> io::Result<()> {
    write_msg(stream, b'd', data)
}

pub(crate) fn write_copy_done(stream: &mut impl Write) -> io::Result<()> {
    write_msg(stream, b'c', &[])
}

pub(crate) fn write_command_complete(stream: &mut impl Write, tag: &str) -> io::Result<()> {
    let mut buf = Vec::with_capacity(tag.len() + 1);
    push_cstr_sanitized(&mut buf, tag);
    write_msg(stream, b'C', &buf)
}

pub(crate) fn write_notice(stream: &mut impl Write, code: &str, message: &str) -> io::Result<()> {
    let mut buf = Vec::new();
    buf.push(b'S');
    push_cstr_sanitized(&mut buf, "WARNING");
    buf.push(b'V');
    push_cstr_sanitized(&mut buf, "WARNING");
    buf.push(b'C');
    push_cstr_sanitized(&mut buf, code);
    buf.push(b'M');
    push_cstr_sanitized(&mut buf, message);
    buf.push(0);
    write_msg(stream, b'N', &buf)
}

pub(crate) fn write_error(stream: &mut impl Write, code: &str, message: &str) -> io::Result<()> {
    write_error_severity(stream, "ERROR", code, message)
}

pub(crate) fn write_fatal(stream: &mut impl Write, code: &str, message: &str) -> io::Result<()> {
    write_error_severity(stream, "FATAL", code, message)
}

fn write_error_severity(
    stream: &mut impl Write,
    severity: &str,
    code: &str,
    message: &str,
) -> io::Result<()> {
    let mut buf = Vec::new();
    buf.push(b'S');
    push_cstr_sanitized(&mut buf, severity);
    buf.push(b'V');
    push_cstr_sanitized(&mut buf, severity);
    buf.push(b'C');
    push_cstr_sanitized(&mut buf, code);
    buf.push(b'M');
    push_cstr_sanitized(&mut buf, message);
    buf.push(0);
    write_msg(stream, b'E', &buf)
}

pub(crate) fn write_param_description(stream: &mut impl Write, oids: &[i32]) -> io::Result<()> {
    let count = i16::try_from(oids.len()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("parameter count {} exceeds pgwire i16 limit", oids.len()),
        )
    })?;
    let mut buf = Vec::with_capacity(2 + 4 * oids.len());
    buf.extend_from_slice(&count.to_be_bytes());
    for &oid in oids {
        buf.extend_from_slice(&oid.to_be_bytes());
    }
    write_msg(stream, b't', &buf)
}

pub(crate) fn write_row_description(
    stream: &mut impl Write,
    cols: &[(String, DataType)],
    formats: &[i16],
) -> io::Result<()> {
    let mut buf = Vec::new();
    let count = i16::try_from(cols.len()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("column count {} exceeds pgwire i16 limit", cols.len()),
        )
    })?;
    buf.extend_from_slice(&count.to_be_bytes());
    for (idx, (name, dt)) in cols.iter().enumerate() {
        let fmt = formats.get(idx).copied().unwrap_or(0);
        let type_size = dt.pg_type_size();
        push_cstr_sanitized(&mut buf, name);
        buf.extend_from_slice(&0_i32.to_be_bytes()); // table OID
        buf.extend_from_slice(&0_i16.to_be_bytes()); // column attr number
        buf.extend_from_slice(&dt.pg_oid().to_be_bytes()); // type OID
        buf.extend_from_slice(&type_size.to_be_bytes()); // type size
        buf.extend_from_slice(&(-1_i32).to_be_bytes()); // type modifier
        buf.extend_from_slice(&fmt.to_be_bytes()); // format code (0 = text, 1 = binary)
    }
    write_msg(stream, b'T', &buf)
}

pub(crate) fn write_row_view(
    stream: &mut impl Write,
    row: rizzdb_core::result::RowView<'_>,
    formats: &[i16],
    scratch: &mut Vec<u8>,
) -> io::Result<()> {
    scratch.clear();
    let count = i16::try_from(row.len()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("column count {} exceeds pgwire i16 limit", row.len()),
        )
    })?;
    scratch.extend_from_slice(&count.to_be_bytes());
    for idx in 0..row.len() {
        let fmt = formats.get(idx).copied().unwrap_or(0);
        let val = row.get(idx);
        let len_at = scratch.len();
        scratch.extend_from_slice(&0_i32.to_be_bytes());
        let present = if fmt == 0 {
            row.column_type(idx).write_pg_text_value(&val, scratch)
        } else {
            row.column_type(idx)
                .write_pg_binary_value(&val, scratch)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?
        };
        if present {
            let cell_len = i32::try_from(scratch.len() - (len_at + 4)).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "wire cell length exceeds pgwire i32 limit",
                )
            })?;
            scratch[len_at..len_at + 4].copy_from_slice(&cell_len.to_be_bytes());
        } else {
            scratch[len_at..len_at + 4].copy_from_slice(&(-1_i32).to_be_bytes());
        }
    }
    let res = write_msg(stream, b'D', scratch);
    const ROW_SCRATCH_RETAIN_CAP: usize = 64 * 1024;
    if scratch.capacity() > ROW_SCRATCH_RETAIN_CAP {
        scratch.clear();
        scratch.shrink_to(ROW_SCRATCH_RETAIN_CAP);
    }
    res
}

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
