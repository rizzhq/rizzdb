//! Buffered PostgreSQL v3.0 wire transport (`Plain` TCP, `rustls` TLS, or in-memory test stream).

use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::poll_io::{PollOutcome, WakeLatch, poll_socket};
use rizzdb_core::Error;
#[cfg(feature = "tls")]
use rizzdb_core::MemoryManager;
#[cfg(feature = "tls")]
use rustls::ServerConfig as RustlsServerConfig;

#[cfg(feature = "tls")]
use super::TrackedTlsConn;

const READ_BUF_CAP: usize = 8 * 1024;
const WRITE_BUF_CAP: usize = 16 * 1024;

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
    statement_timed_out: AtomicBool,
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
            statement_timed_out: AtomicBool::new(false),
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
            statement_timed_out: AtomicBool::new(false),
            write_timeout: Duration::from_secs(30),
            broken: false,
        }
    }

    /// Returns `true` once any outbound write or flush has failed, meaning the wire stream may be
    /// mid-frame and must be closed without emitting further messages (`ADR-0100`).
    pub(crate) fn is_broken(&self) -> bool {
        self.broken
    }

    /// Returns `true` if a statement deadline expired during an outbound write or flush
    /// (`ADR-0125`).
    pub(crate) fn statement_timed_out(&self) -> bool {
        self.statement_timed_out.load(Ordering::Acquire)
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
        if deadline.is_some() {
            self.statement_timed_out.store(false, Ordering::Release);
        }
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
                    statement_timed_out: self.statement_timed_out,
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
            self.statement_timed_out.store(true, Ordering::Release);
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
