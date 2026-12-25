//! Event-driven reactor for pgwire accept, non-blocking pre-auth / `CancelRequest` demux, and
//! HTTP ops endpoints (`ADR-0110`, `ADR-0105`).
//!
//! A single `rizzdb-reactor` thread polls `shutdown_wake`, the pgwire listener, the optional HTTP
//! metrics/probe listener, and all in-flight pre-auth sockets without spawning OS threads for
//! slowloris handshakes, rejections (`53300`/`57P01`), or cleartext `CancelRequest` packets.

use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[cfg(unix)]
use rustix::event::{PollFd, PollFlags, poll};

use crate::poll_io::duration_to_timespec;
use crate::protocol::{self, PreAuthHandoff};
use crate::wire::{self, MAX_STARTUP_MESSAGE_LEN, StartupPacket};
use crate::{
    DEFAULT_AUTH_TIMEOUT, DEFAULT_MAX_PRE_AUTH_CONNECTIONS, ServerRuntime, ShutdownPhase,
    handle_metrics_http,
};

/// Dedicated pre-auth fast-lane capacity reserved for `CancelRequest` and immediate `53300`/`57P01`
/// rejections so slowloris saturation of `max_pre_auth_connections` cannot block `CancelRequest`.
const FAST_LANE_CAP: usize = 64;
/// Short deadline for fast-lane `CancelRequest` / rejection sockets.
const FAST_LANE_TIMEOUT: Duration = Duration::from_secs(2);
/// Maximum concurrent TLS-upgrade rejection/cancel workers when saturated.
const MAX_CONCURRENT_TLS_REJECTORS: usize = 16;
/// Maximum concurrent HTTP ops/metrics request workers.
const MAX_CONCURRENT_METRICS: usize = 16;
/// Maximum `SSLRequest`/`GSSENCRequest` negotiation rounds before startup.
const MAX_PRE_AUTH_ROUNDS: u8 = 2;

// mem-bounded: O(batch) or O(block) bounded scan, decode, or wire buffer
struct PreAuthConn {
    stream: TcpStream,
    len_buf: [u8; 4],
    len_filled: usize,
    body: Vec<u8>,
    expected_body: Option<usize>,
    deadline: Instant,
    fast_lane: bool,
    rounds: u8,
    pending_write: Option<Vec<u8>>,
    write_pos: usize,
    close_after_write: bool,
}

impl PreAuthConn {
    fn new(stream: TcpStream, deadline: Instant, fast_lane: bool) -> Self {
        Self {
            stream,
            len_buf: [0u8; 4],
            len_filled: 0,
            body: Vec::new(),
            expected_body: None,
            deadline,
            fast_lane,
            rounds: 0,
            pending_write: None,
            write_pos: 0,
            close_after_write: false,
        }
    }

    fn reset_read(&mut self) {
        self.len_filled = 0;
        self.body.clear();
        self.expected_body = None;
    }

    fn queue_write(&mut self, bytes: Vec<u8>, close_after: bool) {
        self.pending_write = Some(bytes);
        self.write_pos = 0;
        self.close_after_write = close_after;
    }

    /// Drives a queued non-blocking write. Returns `Ok(true)` if the connection should be closed.
    fn drive_write(&mut self) -> io::Result<bool> {
        let Some(buf) = &self.pending_write else {
            return Ok(false);
        };
        while self.write_pos < buf.len() {
            match self.stream.write(&buf[self.write_pos..]) {
                Ok(0) => return Ok(true),
                Ok(n) => self.write_pos += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(false),
                Err(e) => return Err(e),
            }
        }
        self.pending_write = None;
        self.write_pos = 0;
        Ok(self.close_after_write)
    }

    /// Drives non-blocking incremental reading of a startup/SSL/GSS/Cancel packet.
    /// Returns `Ok(Some(packet))` once a full packet is buffered, `Ok(None)` if more bytes are
    /// needed, or `Err` on EOF/protocol error.
    fn drive_read(&mut self) -> io::Result<Option<StartupPacket>> {
        if self.expected_body.is_none() {
            while self.len_filled < 4 {
                match self.stream.read(&mut self.len_buf[self.len_filled..]) {
                    Ok(0) => {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "pre-auth client closed",
                        ));
                    }
                    Ok(n) => self.len_filled += n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(None),
                    Err(e) => return Err(e),
                }
            }
            let len = i32::from_be_bytes(self.len_buf);
            if len < 8 || (len as usize) > MAX_STARTUP_MESSAGE_LEN {
                return Ok(Some(StartupPacket::Closed));
            }
            let body_len = (len as usize) - 4;
            self.expected_body = Some(body_len);
            self.body.clear();
        }
        let target = self.expected_body.unwrap_or(0);
        let mut chunk = [0u8; 4096];
        while self.body.len() < target {
            let want = (target - self.body.len()).min(chunk.len());
            match self.stream.read(&mut chunk[..want]) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "pre-auth client closed mid-packet",
                    ));
                }
                Ok(n) => self.body.extend_from_slice(&chunk[..n]),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(None),
                Err(e) => return Err(e),
            }
        }
        let pkt = wire::parse_startup_packet_body(&self.body);
        self.reset_read();
        Ok(Some(pkt))
    }
}

fn build_fatal_frame(sqlstate: &str, message: &str) -> Vec<u8> {
    let mut mem = wire::ClientStream::memory(Vec::new());
    let _ = wire::write_fatal(&mut mem, sqlstate, message);
    mem.into_memory_output()
}

struct CounterGuard(Arc<AtomicUsize>);
impl Drop for CounterGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Runs the single event-driven reactor thread until `runtime.is_shutting_down()`, then joins all
/// spawned client and HTTP ops threads (`ADR-0110`).
#[allow(clippy::disallowed_methods)] // OS reactor loop at server boundary (ADR-0011)
pub(crate) fn run_reactor(
    pgwire_listener: TcpListener,
    metrics_listener: Option<TcpListener>,
    runtime: Arc<ServerRuntime>,
    next_pid: Arc<AtomicU32>,
) {
    let _ = pgwire_listener.set_nonblocking(true);
    if let Some(m) = &metrics_listener {
        let _ = m.set_nonblocking(true);
    }

    let mut pre_auth: Vec<PreAuthConn> = Vec::new();
    let mut workers: Vec<JoinHandle<()>> = Vec::new();
    let tls_rejecting = Arc::new(AtomicUsize::new(0));
    let metrics_inflight = Arc::new(AtomicUsize::new(0));
    let normal_cap = runtime
        .max_pre_auth_connections
        .unwrap_or(DEFAULT_MAX_PRE_AUTH_CONNECTIONS);
    let total_cap = normal_cap.saturating_add(FAST_LANE_CAP);
    let mut accept_backoff_until: Option<Instant> = None;
    let mut accept_backoff = Duration::from_millis(5);
    let mut last_accept_err_log: Option<Instant> = None;

    while !runtime.is_shutting_down() {
        if workers.len() > 64 {
            workers.retain(|h| !h.is_finished());
        }

        let now = Instant::now();
        // Reap timed-out pre-auth sockets before polling.
        pre_auth.retain(|c| now < c.deadline);

        let mut next_wake: Option<Instant> = accept_backoff_until;
        for c in &pre_auth {
            next_wake = Some(match next_wake {
                Some(prev) => prev.min(c.deadline),
                None => c.deadline,
            });
        }

        #[cfg(unix)]
        {
            let poll_pgwire =
                pre_auth.len() < total_cap && accept_backoff_until.is_none_or(|until| now >= until);
            if accept_backoff_until.is_some_and(|until| now >= until) {
                accept_backoff_until = None;
            }
            let timeout =
                next_wake.map(|dl| duration_to_timespec(dl.saturating_duration_since(now)));

            let mut fds: Vec<PollFd<'_>> = Vec::with_capacity(3 + pre_auth.len());
            fds.push(PollFd::new(runtime.shutdown_wake.reader(), PollFlags::IN));
            let pgwire_idx = if poll_pgwire {
                let idx = fds.len();
                fds.push(PollFd::new(&pgwire_listener, PollFlags::IN));
                Some(idx)
            } else {
                None
            };
            let metrics_idx = metrics_listener.as_ref().map(|ml| {
                let idx = fds.len();
                fds.push(PollFd::new(ml, PollFlags::IN));
                idx
            });
            let pre_auth_base = fds.len();
            for c in &pre_auth {
                let events = if c.pending_write.is_some() {
                    PollFlags::OUT
                } else {
                    PollFlags::IN
                };
                fds.push(PollFd::new(&c.stream, events));
            }

            let poll_res = poll(&mut fds, timeout.as_ref());
            if let Err(e) = poll_res {
                if e == rustix::io::Errno::INTR {
                    continue;
                }
                thread::sleep(Duration::from_millis(5));
                continue;
            }

            let shutdown_ready = !fds[0].revents().is_empty();
            let pgwire_ready = pgwire_idx.is_some_and(|i| !fds[i].revents().is_empty());
            let metrics_ready = metrics_idx.is_some_and(|i| !fds[i].revents().is_empty());
            let ready_flags: Vec<PollFlags> =
                fds[pre_auth_base..].iter().map(PollFd::revents).collect();
            drop(fds);

            if shutdown_ready || runtime.is_shutting_down() {
                break;
            }

            // 1. Service HTTP ops/metrics listener.
            if metrics_ready && let Some(ml) = &metrics_listener {
                accept_metrics_connections(ml, &runtime, &metrics_inflight, &mut workers);
            }

            // 2. Drive existing pre-auth sockets (non-blocking).
            drive_pre_auth_connections(
                &mut pre_auth,
                &ready_flags,
                &runtime,
                &next_pid,
                &tls_rejecting,
                &mut workers,
            );

            // 3. Accept newly arrived pgwire TCP connections.
            if pgwire_ready {
                accept_pgwire_connections(
                    &pgwire_listener,
                    &mut pre_auth,
                    &runtime,
                    normal_cap,
                    total_cap,
                    &mut accept_backoff,
                    &mut accept_backoff_until,
                    &mut last_accept_err_log,
                );
            }
        }
        #[cfg(not(unix))]
        {
            if let Some(ml) = &metrics_listener {
                accept_metrics_connections(ml, &runtime, &metrics_inflight, &mut workers);
            }
            accept_pgwire_connections(
                &pgwire_listener,
                &mut pre_auth,
                &runtime,
                normal_cap,
                total_cap,
                &mut accept_backoff,
                &mut accept_backoff_until,
                &mut last_accept_err_log,
            );
            let dummy = vec![(); pre_auth.len()];
            let _ = dummy;
            thread::sleep(Duration::from_millis(10));
        }
    }

    // Drop all remaining unauthenticated sockets before joining workers.
    pre_auth.clear();
    for h in workers {
        let _ = h.join();
    }
}

#[allow(clippy::disallowed_methods)]
fn accept_metrics_connections(
    listener: &TcpListener,
    runtime: &Arc<ServerRuntime>,
    inflight: &Arc<AtomicUsize>,
    workers: &mut Vec<JoinHandle<()>>,
) {
    loop {
        match listener.accept() {
            Ok((mut stream, _peer)) => {
                if runtime.is_shutting_down() {
                    break;
                }
                if inflight.fetch_add(1, Ordering::AcqRel) >= MAX_CONCURRENT_METRICS {
                    inflight.fetch_sub(1, Ordering::AcqRel);
                    continue;
                }
                let rt = Arc::clone(runtime);
                let slot = Arc::clone(inflight);
                if let Ok(h) = thread::Builder::new()
                    .name("rizzdb-metrics-req".to_owned())
                    .spawn(move || {
                        let _guard = CounterGuard(slot);
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            let _ = stream.set_nonblocking(false);
                            let _ = handle_metrics_http(&mut stream, &rt);
                        }));
                    })
                {
                    workers.push(h);
                } else {
                    inflight.fetch_sub(1, Ordering::AcqRel);
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => {
                runtime
                    .metrics
                    .accept_errors
                    .fetch_add(1, Ordering::Relaxed);
                break;
            }
        }
    }
}

#[allow(clippy::disallowed_methods, clippy::too_many_arguments)]
fn accept_pgwire_connections(
    listener: &TcpListener,
    pre_auth: &mut Vec<PreAuthConn>,
    runtime: &Arc<ServerRuntime>,
    normal_cap: usize,
    total_cap: usize,
    backoff: &mut Duration,
    backoff_until: &mut Option<Instant>,
    last_err_log: &mut Option<Instant>,
) {
    const MIN_BACKOFF: Duration = Duration::from_millis(5);
    const MAX_BACKOFF: Duration = Duration::from_millis(100);

    while pre_auth.len() < total_cap {
        match listener.accept() {
            Ok((stream, _peer)) => {
                *backoff = MIN_BACKOFF;
                if runtime.is_shutting_down() {
                    break;
                }
                if stream.set_nonblocking(true).is_err() {
                    continue;
                }
                let _ = stream.set_nodelay(true);
                let active_full = runtime.is_active_full();
                let draining = runtime.phase() != ShutdownPhase::Running;
                let normal_count = pre_auth.iter().filter(|c| !c.fast_lane).count()
                    + runtime.metrics.pre_auth_active.load(Ordering::Acquire);
                let fast_lane = draining || active_full || normal_count >= normal_cap;
                let deadline = if fast_lane {
                    Instant::now() + FAST_LANE_TIMEOUT
                } else {
                    Instant::now() + DEFAULT_AUTH_TIMEOUT
                };
                pre_auth.push(PreAuthConn::new(stream, deadline, fast_lane));
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                *backoff = MIN_BACKOFF;
                break;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => {
                runtime
                    .metrics
                    .accept_errors
                    .fetch_add(1, Ordering::Relaxed);
                let now = Instant::now();
                if last_err_log
                    .is_none_or(|prev| now.duration_since(prev) >= Duration::from_secs(1))
                {
                    eprintln!("rizzdb-server (pgwire): accept error (retrying): {e}");
                    *last_err_log = Some(now);
                }
                *backoff_until = Some(now + *backoff);
                *backoff = (*backoff * 2).min(MAX_BACKOFF);
                break;
            }
        }
    }
}

#[cfg(unix)]
#[allow(clippy::disallowed_methods)]
fn drive_pre_auth_connections(
    pre_auth: &mut Vec<PreAuthConn>,
    ready_flags: &[PollFlags],
    runtime: &Arc<ServerRuntime>,
    next_pid: &Arc<AtomicU32>,
    tls_rejecting: &Arc<AtomicUsize>,
    workers: &mut Vec<JoinHandle<()>>,
) {
    for i in (0..pre_auth.len()).rev() {
        let rev = ready_flags.get(i).copied().unwrap_or(PollFlags::empty());
        if rev.is_empty() {
            continue;
        }
        if rev.contains(PollFlags::ERR) || rev.contains(PollFlags::NVAL) {
            pre_auth.swap_remove(i);
            continue;
        }
        if pre_auth[i].pending_write.is_some() {
            if matches!(pre_auth[i].drive_write(), Ok(true) | Err(_)) {
                pre_auth.swap_remove(i);
            }
            continue;
        }
        let pkt = match pre_auth[i].drive_read() {
            Ok(Some(p)) => p,
            Ok(None) => {
                if rev.contains(PollFlags::HUP) {
                    pre_auth.swap_remove(i);
                }
                continue;
            }
            Err(_) => {
                pre_auth.swap_remove(i);
                continue;
            }
        };

        match pkt {
            StartupPacket::CancelRequest { pid, secret_key } => {
                // Fast-path inline CancelRequest (`ADR-0110`, `ADR-0105`): zero thread spawn,
                // immune to `max_connections` and pre-auth slowloris saturation.
                if !runtime.require_tls {
                    protocol::handle_cancel_request_inline(runtime, pid, secret_key);
                }
                pre_auth.swap_remove(i);
            }
            StartupPacket::GssEncRequest => {
                if pre_auth[i].rounds >= MAX_PRE_AUTH_ROUNDS {
                    pre_auth.swap_remove(i);
                    continue;
                }
                pre_auth[i].rounds += 1;
                pre_auth[i].queue_write(b"N".to_vec(), false);
                if matches!(pre_auth[i].drive_write(), Ok(true) | Err(_)) {
                    pre_auth.swap_remove(i);
                }
            }
            StartupPacket::SslRequest => {
                if pre_auth[i].rounds >= MAX_PRE_AUTH_ROUNDS {
                    pre_auth.swap_remove(i);
                    continue;
                }
                pre_auth[i].rounds += 1;
                #[cfg(feature = "tls")]
                let has_tls = runtime.tls_config.is_some();
                #[cfg(not(feature = "tls"))]
                let has_tls = false;

                if !has_tls {
                    pre_auth[i].queue_write(b"N".to_vec(), false);
                    if matches!(pre_auth[i].drive_write(), Ok(true) | Err(_)) {
                        pre_auth.swap_remove(i);
                    }
                    continue;
                }

                // TLS enabled: hand off socket to either a normal connection worker or a bounded
                // TLS-rejector/cancel worker if draining or saturated.
                let conn = pre_auth.swap_remove(i);
                let draining = runtime.phase() != ShutdownPhase::Running;
                let active_full = runtime.is_active_full();
                if draining || active_full || conn.fast_lane {
                    spawn_tls_reject_or_cancel(conn.stream, runtime, tls_rejecting, workers);
                } else if let Some(guard) = runtime.try_acquire_pre_auth() {
                    spawn_client_worker(
                        conn.stream,
                        runtime,
                        next_pid,
                        guard,
                        PreAuthHandoff::SslUpgrade,
                        workers,
                    );
                } else {
                    spawn_tls_reject_or_cancel(conn.stream, runtime, tls_rejecting, workers);
                }
            }
            StartupPacket::Startup { params } => {
                if runtime.phase() != ShutdownPhase::Running {
                    runtime
                        .metrics
                        .connections_rejected
                        .fetch_add(1, Ordering::Relaxed);
                    let frame = build_fatal_frame(
                        "57P01",
                        "terminating connection due to administrator command",
                    );
                    pre_auth[i].queue_write(frame, true);
                    if matches!(pre_auth[i].drive_write(), Ok(true) | Err(_)) {
                        pre_auth.swap_remove(i);
                    }
                    continue;
                }
                let active_full = runtime.is_active_full();
                if active_full || pre_auth[i].fast_lane {
                    runtime
                        .metrics
                        .connections_rejected
                        .fetch_add(1, Ordering::Relaxed);
                    eprintln!(
                        "rizzdb-server event=connection_saturated reason={} active={} pre_auth={}",
                        if active_full {
                            "max_connections"
                        } else {
                            "max_pre_auth_connections"
                        },
                        runtime.metrics.connections_active.load(Ordering::Acquire),
                        runtime.metrics.pre_auth_active.load(Ordering::Acquire),
                    );
                    let frame = build_fatal_frame("53300", "too many connections");
                    pre_auth[i].queue_write(frame, true);
                    if matches!(pre_auth[i].drive_write(), Ok(true) | Err(_)) {
                        pre_auth.swap_remove(i);
                    }
                    continue;
                }
                if let Some(guard) = runtime.try_acquire_pre_auth() {
                    let conn = pre_auth.swap_remove(i);
                    spawn_client_worker(
                        conn.stream,
                        runtime,
                        next_pid,
                        guard,
                        PreAuthHandoff::Startup { params },
                        workers,
                    );
                } else {
                    runtime
                        .metrics
                        .connections_rejected
                        .fetch_add(1, Ordering::Relaxed);
                    let frame = build_fatal_frame("53300", "too many connections");
                    pre_auth[i].queue_write(frame, true);
                    if matches!(pre_auth[i].drive_write(), Ok(true) | Err(_)) {
                        pre_auth.swap_remove(i);
                    }
                }
            }
            StartupPacket::InvalidEncoding(msg) => {
                let frame = build_fatal_frame("22021", &msg);
                pre_auth[i].queue_write(frame, true);
                if matches!(pre_auth[i].drive_write(), Ok(true) | Err(_)) {
                    pre_auth.swap_remove(i);
                }
            }
            StartupPacket::Closed => {
                pre_auth.swap_remove(i);
            }
        }
    }
}

#[allow(clippy::disallowed_methods)]
fn spawn_client_worker(
    stream: TcpStream,
    runtime: &Arc<ServerRuntime>,
    next_pid: &Arc<AtomicU32>,
    pre_auth_guard: crate::PreAuthGuard,
    handoff: PreAuthHandoff,
    workers: &mut Vec<JoinHandle<()>>,
) {
    let pid = next_pid.fetch_add(1, Ordering::Relaxed);
    let client_rt = Arc::clone(runtime);
    client_rt
        .metrics
        .connections_total
        .fetch_add(1, Ordering::Relaxed);
    let builder = thread::Builder::new().name(format!("rizzdb-conn-{pid}"));
    #[cfg(debug_assertions)]
    let builder = builder.stack_size(8 * 1024 * 1024);
    if let Ok(h) = builder.spawn(move || {
        protocol::handle_client_handoff(stream, client_rt, pid, Some(pre_auth_guard), handoff);
    }) {
        workers.push(h);
    }
}

#[allow(clippy::disallowed_methods)]
fn spawn_tls_reject_or_cancel(
    stream: TcpStream,
    runtime: &Arc<ServerRuntime>,
    tls_rejecting: &Arc<AtomicUsize>,
    workers: &mut Vec<JoinHandle<()>>,
) {
    if tls_rejecting.fetch_add(1, Ordering::AcqRel) >= MAX_CONCURRENT_TLS_REJECTORS {
        tls_rejecting.fetch_sub(1, Ordering::AcqRel);
        runtime
            .metrics
            .connections_rejected
            .fetch_add(1, Ordering::Relaxed);
        return;
    }
    let slot = Arc::clone(tls_rejecting);
    let rt = Arc::clone(runtime);
    if let Ok(h) = thread::Builder::new()
        .name("rizzdb-tls-reject".to_owned())
        .spawn(move || {
            let _guard = CounterGuard(slot);
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                handle_tls_reject_or_cancel(stream, &rt);
            }));
        })
    {
        workers.push(h);
    } else {
        tls_rejecting.fetch_sub(1, Ordering::AcqRel);
        runtime
            .metrics
            .connections_rejected
            .fetch_add(1, Ordering::Relaxed);
    }
}

/// Completes a TLS upgrade on a saturated/draining connection so TLS-wrapped `CancelRequest`
/// packets still cancel running queries and `Startup` receives `57P01` or `53300`.
#[allow(clippy::disallowed_methods)]
fn handle_tls_reject_or_cancel(tcp: TcpStream, runtime: &ServerRuntime) {
    let _ = tcp.set_nonblocking(false);
    let _ = tcp.set_nodelay(true);
    let _ = tcp.set_read_timeout(Some(Duration::from_millis(250)));
    let mut stream = wire::ClientStream::plain(tcp);
    stream.set_wake_latch(Arc::clone(&runtime.shutdown_wake));
    stream.set_write_control(Arc::clone(&runtime.shutdown), None, FAST_LANE_TIMEOUT);
    let deadline = Some(Instant::now() + FAST_LANE_TIMEOUT);

    #[cfg(feature = "tls")]
    if let Some(tls_cfg) = &runtime.tls_config {
        if stream.write_all(b"S").is_err() || stream.flush().is_err() {
            return;
        }
        match stream.upgrade_tls(
            Arc::clone(tls_cfg),
            runtime.engine.memory_manager(),
            &runtime.shutdown,
            deadline,
            FAST_LANE_TIMEOUT,
        ) {
            Ok(tls_stream) => stream = tls_stream,
            Err(_) => return,
        }
    }

    match wire::read_startup_packet(&mut stream, &runtime.shutdown, deadline) {
        Ok(StartupPacket::CancelRequest { pid, secret_key }) => {
            protocol::handle_cancel_request(&stream, runtime, pid, secret_key);
        }
        Ok(StartupPacket::Startup { .. }) => {
            runtime
                .metrics
                .connections_rejected
                .fetch_add(1, Ordering::Relaxed);
            let (code, msg) = if runtime.phase() != ShutdownPhase::Running {
                (
                    "57P01",
                    "terminating connection due to administrator command",
                )
            } else {
                ("53300", "too many connections")
            };
            let _ = wire::write_fatal(&mut stream, code, msg);
            let _ = stream.flush();
        }
        _ => {
            runtime
                .metrics
                .connections_rejected
                .fetch_add(1, Ordering::Relaxed);
        }
    }
}
