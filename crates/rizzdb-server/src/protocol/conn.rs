//! Connection lifecycle, event-driven idle/timeout polling, and connection-boundary panic
//! teardown (`ADR-0110`, `ADR-0105`).

use std::io::{self, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use rizzdb_core::Error;
use rizzdb_query::{SessionGucs, SqlSession};

use crate::scram::{constant_time_eq, random_cancel_key};
use crate::wire::{
    ClientStream, MAX_MESSAGE_LEN, StartupPacket, format_wire_tag, read_startup_packet, sqlstate,
    write_auth_ok, write_backend_key, write_bind_complete, write_close_complete, write_error,
    write_fatal, write_param_status, write_parse_complete, write_ready,
};
use crate::{
    CancelReason, CancelSlot, DEFAULT_AUTH_TIMEOUT, PreAuthGuard, ServerRuntime, ShutdownPhase,
};

use super::auth::authenticate;
use super::extended::{handle_bind, handle_close, handle_describe, handle_execute, handle_parse};
use super::session::{DEFAULT_FRAME_AND_WRITE_TIMEOUT, SessionState};
use super::simple::{
    aborted_sqlstate, flush_param_statuses, format_session_error, handle_simple_query,
};

/// Pre-authentication state handed off from the non-blocking reactor to a connection worker.
pub(crate) enum PreAuthHandoff {
    /// Reactor received `SSLRequest` and TLS is enabled; worker must send `'S'`, complete the TLS
    /// handshake, and read the post-TLS startup/cancel packet.
    SslUpgrade,
    /// Reactor already parsed the cleartext `Startup` packet.
    Startup { params: Vec<(String, String)> },
}

/// Entry point for a TCP connection handed off by [`crate::reactor`].
pub(crate) fn handle_client_handoff(
    tcp: TcpStream,
    runtime: Arc<ServerRuntime>,
    pid: u32,
    pre_auth_guard: Option<PreAuthGuard>,
    handoff: PreAuthHandoff,
) {
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = tcp.set_nonblocking(false);
        let _ = tcp.set_nodelay(true);
        // Defensive fallback for partial TLS records; idle waits sleep in `poll` with exact
        // deadlines and zero 100 ms ticks (`ADR-0110`).
        let _ = tcp.set_read_timeout(Some(Duration::from_millis(250)));
        let frame_timeout = runtime
            .connection_timeout
            .unwrap_or(DEFAULT_FRAME_AND_WRITE_TIMEOUT)
            .min(DEFAULT_FRAME_AND_WRITE_TIMEOUT);
        let _ = tcp.set_write_timeout(Some(frame_timeout));

        let mut stream = ClientStream::plain(tcp);
        stream.set_wake_latch(Arc::clone(&runtime.shutdown_wake));
        let auth_timeout = frame_timeout.min(DEFAULT_AUTH_TIMEOUT);
        stream.set_write_control(Arc::clone(&runtime.shutdown), None, auth_timeout);
        let startup_deadline = Some(crate::clock::deadline(auth_timeout));

        let startup_params = match handoff {
            PreAuthHandoff::Startup { params } => params,
            PreAuthHandoff::SslUpgrade => {
                #[cfg(feature = "tls")]
                if let Some(tls_cfg) = &runtime.tls_config {
                    if stream.write_all(b"S").is_err() || stream.flush().is_err() {
                        return Ok(());
                    }
                    match stream.upgrade_tls(
                        Arc::clone(tls_cfg),
                        runtime.engine.memory_manager(),
                        &runtime.shutdown,
                        startup_deadline,
                        auth_timeout,
                    ) {
                        Ok(tls_stream) => stream = tls_stream,
                        Err(e) if e.kind() == io::ErrorKind::TimedOut => {
                            runtime
                                .metrics
                                .connection_timeouts
                                .fetch_add(1, Ordering::Relaxed);
                            return Ok(());
                        }
                        Err(_) => return Ok(()),
                    }
                } else {
                    if stream.write_all(b"N").is_err() || stream.flush().is_err() {
                        return Ok(());
                    }
                }
                #[cfg(not(feature = "tls"))]
                {
                    if stream.write_all(b"N").is_err() || stream.flush().is_err() {
                        return Ok(());
                    }
                }
                match read_startup_after_upgrade(&mut stream, &runtime, startup_deadline)? {
                    Some(params) => params,
                    None => return Ok(()),
                }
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
    }));
    match res {
        Ok(Ok(())) => {}
        Ok(Err(err))
            if matches!(
                err.kind(),
                io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset
            ) => {}
        Ok(Err(err)) => {
            eprintln!("rizzdb-server event=client_disconnect pid={pid} error={err:?}");
        }
        Err(payload) => {
            eprintln!(
                "rizzdb-server event=connection_panic pid={pid} payload={:?}",
                panic_payload_str(&payload)
            );
        }
    }
}

fn read_startup_after_upgrade(
    stream: &mut ClientStream,
    runtime: &ServerRuntime,
    deadline: Option<Instant>,
) -> io::Result<Option<Vec<(String, String)>>> {
    loop {
        match read_startup_packet(stream, &runtime.shutdown, deadline) {
            Ok(StartupPacket::SslRequest | StartupPacket::GssEncRequest) => {
                // Reject nested SSLRequest inside an already-TLS connection (`ADR-0105`).
                if stream.is_tls() {
                    return Ok(None);
                }
                stream.write_all(b"N")?;
                stream.flush()?;
            }
            Ok(StartupPacket::CancelRequest {
                pid: target_pid,
                secret_key: target_key,
            }) => {
                handle_cancel_request(stream, runtime, target_pid, target_key);
                return Ok(None);
            }
            Ok(StartupPacket::InvalidEncoding(msg)) => {
                let _ = write_fatal(stream, "22021", &msg);
                let _ = stream.flush();
                return Ok(None);
            }
            Ok(StartupPacket::Closed) => return Ok(None),
            Ok(StartupPacket::Startup { params }) => return Ok(Some(params)),
            Err(e) if e.kind() == io::ErrorKind::TimedOut => {
                runtime
                    .metrics
                    .connection_timeouts
                    .fetch_add(1, Ordering::Relaxed);
                return Ok(None);
            }
            Err(_) => return Ok(None),
        }
    }
}

/// Deterministic in-memory entrypoint used by the `pgwire` fuzz harness.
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
    let startup_deadline = Some(crate::clock::deadline(auth_timeout));

    let Some(startup_params) = read_startup_after_upgrade(stream, &runtime, startup_deadline)?
    else {
        return Ok(());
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

/// Services a `CancelRequest` after checking `require_tls` against `stream`.
pub(crate) fn handle_cancel_request(
    stream: &ClientStream,
    runtime: &ServerRuntime,
    target_pid: u32,
    target_key: u32,
) {
    if runtime.require_tls && !stream.is_tls() {
        return;
    }
    handle_cancel_request_inline(runtime, target_pid, target_key);
}

/// O(1) inline `CancelRequest` dispatch (called directly from the pre-auth reactor or post-TLS).
pub(crate) fn handle_cancel_request_inline(
    runtime: &ServerRuntime,
    target_pid: u32,
    target_key: u32,
) {
    if let Ok(map) = runtime.active_cancels.lock()
        && let Some((expected_key, slot)) = map.get(&target_pid)
        && constant_time_eq(&expected_key.to_be_bytes(), &target_key.to_be_bytes())
    {
        slot.trigger(CancelReason::UserRequest);
    }
}

fn panic_payload_str(payload: &(dyn std::any::Any + Send)) -> &str {
    if let Some(s) = payload.downcast_ref::<&str>() {
        s
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.as_str()
    } else {
        "non-string panic payload"
    }
}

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

    // Reject new logins immediately once two-phase drain starts (`ADR-0110`).
    if runtime.phase() != ShutdownPhase::Running {
        drop(pre_auth_guard);
        runtime
            .metrics
            .connections_rejected
            .fetch_add(1, Ordering::Relaxed);
        let _ = write_fatal(
            stream,
            "57P01",
            "terminating connection due to administrator command",
        );
        let _ = stream.flush();
        return Ok(());
    }

    // Enforce require_tls if configured.
    if runtime.require_tls && !stream.is_tls() {
        eprintln!("rizzdb-server event=tls_required_rejected pid={pid}");
        runtime
            .metrics
            .auth_failures
            .fetch_add(1, Ordering::Relaxed);
        let _ = write_fatal(stream, "28000", "TLS connection is required");
        let _ = stream.flush();
        return Ok(());
    }

    // 2. Authentication.
    let principal_mode = match &runtime.auth {
        Some(auth) => match authenticate(
            stream,
            auth,
            runtime.tls_cert_hash.as_ref().map(|h| h.as_slice()),
            &startup_params,
            &runtime.shutdown,
            startup_deadline,
        )? {
            Some(mode) => mode,
            None => {
                runtime
                    .metrics
                    .auth_failures
                    .fetch_add(1, Ordering::Relaxed);
                return Ok(());
            }
        },
        None => crate::PrincipalMode::ReadWrite,
    };
    let principal_read_only = principal_mode == crate::PrincipalMode::ReadOnly;

    // Release the pre-auth handshake slot and atomically acquire an authenticated session slot.
    drop(pre_auth_guard);
    if runtime.phase() != ShutdownPhase::Running {
        runtime
            .metrics
            .connections_rejected
            .fetch_add(1, Ordering::Relaxed);
        let _ = write_fatal(
            stream,
            "57P01",
            "terminating connection due to administrator command",
        );
        let _ = stream.flush();
        return Ok(());
    }
    let Some(_active_guard) = runtime.try_acquire_active() else {
        eprintln!("rizzdb-server event=connection_saturated reason=max_connections pid={pid}");
        runtime
            .metrics
            .connections_rejected
            .fetch_add(1, Ordering::Relaxed);
        let _ = write_fatal(stream, "53300", "too many connections");
        let _ = stream.flush();
        return Ok(());
    };
    if runtime.phase() != ShutdownPhase::Running {
        drop(_active_guard);
        runtime
            .metrics
            .connections_rejected
            .fetch_add(1, Ordering::Relaxed);
        let _ = write_fatal(
            stream,
            "57P01",
            "terminating connection due to administrator command",
        );
        let _ = stream.flush();
        return Ok(());
    }

    // 3. Startup completion.
    let secret_key = random_cancel_key();
    let cancel_slot = CancelSlot::new();
    let cancel_flag = Arc::clone(cancel_slot.flag());
    if let Ok(mut map) = runtime.active_cancels.lock() {
        map.insert(pid, (secret_key, cancel_slot.clone()));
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

    let gucs = match SessionGucs::try_from_startup_with_policy(
        &startup_params,
        runtime.statement_timeout,
        principal_read_only,
    ) {
        Ok(g) => g,
        Err(err) => {
            let code = sqlstate(&err);
            write_fatal(stream, code, &err.to_string())?;
            stream.flush()?;
            return Ok(());
        }
    };
    write_auth_ok(stream)?;
    write_param_status(stream, "server_version", "19.0 (RizzDB)")?;
    write_param_status(stream, "server_encoding", "UTF8")?;
    write_param_status(stream, "client_encoding", &gucs.cur().client_encoding)?;
    write_param_status(stream, "application_name", &gucs.cur().application_name)?;
    write_param_status(stream, "standard_conforming_strings", "on")?;
    write_param_status(stream, "DateStyle", &gucs.cur().date_style)?;
    write_param_status(stream, "IntervalStyle", &gucs.cur().interval_style)?;
    write_param_status(stream, "integer_datetimes", "on")?;
    write_param_status(stream, "TimeZone", &gucs.cur().time_zone)?;
    write_backend_key(stream, pid, secret_key)?;
    write_ready(stream, b'I')?;
    stream.flush()?;

    let disconnect_tcp = stream.try_clone_tcp().map(Arc::new);
    let state = SessionState {
        pid,
        session: runtime.engine.session(),
        engine: Arc::clone(&runtime.engine),
        query_pool: runtime.query_pool.clone(),
        session_pool: Arc::clone(&runtime.session_pool),
        pressure: Arc::clone(&runtime.pressure),
        sql: SqlSession::new(Arc::downgrade(&runtime.engine), gucs),
        statements: rizzdb_core::FoldMap::with_seed(runtime.engine.next_stmt_hash_seed()),
        statements_bytes: 0,
        portals: rizzdb_core::FoldMap::with_seed(runtime.engine.next_stmt_hash_seed()),
        row_scratch: Vec::with_capacity(256),
        skip_until_sync: false,
        cancel_flag,
        cancel_slot,
        shutdown: Arc::clone(&runtime.shutdown),
        max_statement_timeout: runtime.statement_timeout,
        frame_timeout,
        allow_maintenance: runtime.allow_maintenance && !principal_read_only,
        disconnect_tcp,
    };

    if propagate_panics {
        run_session_loop(stream, state, &runtime, pid, frame_timeout)
    } else {
        // Connection-boundary panic teardown (`ADR-0110`): `state` is moved into the closure so
        // any unwind immediately drops `SessionState` (rolling back `OwnedTxn` and releasing
        // snapshot pins / memory reservations). Never reuse `&mut SessionState` after a panic.
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_session_loop(stream, state, &runtime, pid, frame_timeout)
        })) {
            Ok(res) => res,
            Err(payload) => {
                eprintln!(
                    "rizzdb-server event=connection_panic pid={pid} payload={:?}",
                    panic_payload_str(&payload)
                );
                if !stream.is_broken() {
                    let _ =
                        write_fatal(stream, "XX000", "internal error during statement execution");
                    let _ = stream.flush();
                }
                Ok(())
            }
        }
    }
}

fn run_session_loop(
    stream: &mut ClientStream,
    mut state: SessionState,
    runtime: &ServerRuntime,
    pid: u32,
    frame_timeout: Duration,
) -> io::Result<()> {
    let mut last_activity = crate::clock::now();

    loop {
        if runtime.is_shutting_down() {
            break;
        }
        // During two-phase drain, close idle connections (no active explicit/implicit txn)
        // immediately while allowing active transactions to finish up to `shutdown_drain_timeout`.
        if runtime.phase() == ShutdownPhase::Draining && !state.in_transaction() {
            let _ = write_fatal(
                stream,
                "57P01",
                "terminating connection due to administrator command",
            );
            let _ = stream.flush();
            break;
        }

        let idle_deadline = compute_idle_deadline(last_activity, &state, runtime);
        // Poll `drain_wake` only when idle so active explicit transactions do not busy-wake
        // while finishing during `ShutdownPhase::Draining` (`ADR-0110`).
        let drain_wake = (!state.in_transaction()).then_some(runtime.drain_wake.as_ref());

        let frame = match crate::wire::try_read_message_metered(
            stream,
            &runtime.shutdown,
            drain_wake,
            idle_deadline,
            MAX_MESSAGE_LEN,
            frame_timeout,
            Some(&state.session_pool),
        ) {
            Ok(Some(f)) => {
                last_activity = crate::clock::now();
                f
            }
            Ok(None) => {
                if handle_idle_wakeup(stream, &mut state, runtime, last_activity) {
                    break;
                }
                continue;
            }
            Err(e) if e.kind() == io::ErrorKind::OutOfMemory => {
                state.sql.rollback_explicit();
                state.portals.clear();
                let _ = write_fatal(stream, "53200", &e.to_string());
                let _ = stream.flush();
                break;
            }
            Err(e) if e.kind() == io::ErrorKind::TimedOut => {
                state.sql.rollback_explicit();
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

        if frame.tag == b'X' {
            break;
        }
        if !dispatch_message(stream, &mut state, runtime, pid, frame)? {
            break;
        }
    }

    // Dropping `state` rolls back any active `OwnedTxn` and releases pins / `MemoryReservation`s.
    Ok(())
}

fn compute_idle_deadline(
    last_activity: Instant,
    state: &SessionState,
    runtime: &ServerRuntime,
) -> Option<Instant> {
    let txn_dl = if state.in_transaction() {
        runtime
            .idle_in_transaction_timeout
            .map(|d| last_activity + d)
    } else {
        None
    };
    let conn_dl = runtime.connection_timeout.map(|d| last_activity + d);
    match (txn_dl, conn_dl) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

/// Handles a non-message wakeup (drain, shutdown, or idle timeout). Returns `true` to close the
/// connection.
fn handle_idle_wakeup(
    stream: &mut ClientStream,
    state: &mut SessionState,
    runtime: &ServerRuntime,
    last_activity: Instant,
) -> bool {
    if runtime.is_shutting_down() {
        return true;
    }
    if runtime.phase() == ShutdownPhase::Draining && !state.in_transaction() {
        let _ = write_fatal(
            stream,
            "57P01",
            "terminating connection due to administrator command",
        );
        let _ = stream.flush();
        return true;
    }
    let idle = crate::clock::elapsed(last_activity);
    if let Some(txn_timeout) = runtime.idle_in_transaction_timeout
        && state.in_transaction()
        && idle >= txn_timeout
    {
        state.sql.rollback_explicit();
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
        return true;
    }
    if let Some(conn_timeout) = runtime.connection_timeout
        && idle >= conn_timeout
    {
        state.sql.rollback_explicit();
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
        return true;
    }
    false
}

/// Dispatches a single authenticated pgwire message. Returns `Ok(true)` to continue the session.
fn dispatch_message(
    stream: &mut ClientStream,
    state: &mut SessionState,
    runtime: &ServerRuntime,
    pid: u32,
    mut frame: crate::wire::WireFrame,
) -> io::Result<bool> {
    let tag = frame.tag;
    if state.skip_until_sync {
        drop(frame);
        if tag == b'S' {
            state.skip_until_sync = false;
            state.cancel_slot.reset();
            if !state.in_explicit_block() {
                state.portals.clear();
            }
            write_ready(stream, state.ready_status())?;
            stream.flush()?;
        } else if tag == b'H' {
            stream.flush()?;
        }
        return Ok(true);
    }

    if let Some(err) = frame.oom.take() {
        drop(frame);
        if tag == b'Q' {
            state.mark_error();
            write_error(stream, sqlstate(&err), &err.to_string())?;
            flush_param_statuses(stream, state)?;
            write_ready(stream, state.ready_status())?;
            stream.flush()?;
        } else {
            send_extended_error(stream, state, &err)?;
        }
        return Ok(true);
    }

    if !state.in_implicit_transaction() {
        state.cancel_slot.reset();
    }

    match tag {
        b'Q' => dispatch_simple_query(stream, state, runtime, frame)?,
        b'P' => match handle_parse(state, frame.body, frame.session_slot) {
            Ok(()) => write_parse_complete(stream)?,
            Err(err) => send_extended_error(stream, state, &err)?,
        },
        b'B' => match handle_bind(state, frame.body, frame.session_slot) {
            Ok(()) => write_bind_complete(stream)?,
            Err(err) => send_extended_error(stream, state, &err)?,
        },
        b'D' => {
            if let Err(err) = handle_describe(stream, state, &frame.body) {
                if is_fatal_write_err(&err) || stream.is_broken() {
                    return Err(io::Error::new(io::ErrorKind::BrokenPipe, err.to_string()));
                }
                send_extended_error(stream, state, &err)?;
            }
        }
        b'E' => {
            if let Err(copy_err) = handle_execute(stream, state, runtime, &frame.body) {
                let err = match copy_err {
                    crate::copy::CopyError::Desync(cause) => {
                        let (code, msg) = super::simple::copy_desync_response(state, &cause);
                        let _ = write_fatal(stream, code, &msg);
                        let _ = stream.flush();
                        return Err(io::Error::new(io::ErrorKind::BrokenPipe, cause.to_string()));
                    }
                    crate::copy::CopyError::Engine(err) => err,
                };
                if is_fatal_write_err(&err) || stream.is_broken() {
                    if stream.statement_timed_out() {
                        eprintln!("rizzdb-server event=statement_timeout pid={pid} reason={err:?}");
                    }
                    return Err(io::Error::new(io::ErrorKind::BrokenPipe, err.to_string()));
                }
                if matches!(&err, Error::Io(io) if io.op == "copy_read") {
                    let code = aborted_sqlstate(state, &err);
                    let msg = format_session_error(state, &err);
                    let _ = write_fatal(stream, code, &msg);
                    let _ = stream.flush();
                    return Err(io::Error::new(io::ErrorKind::BrokenPipe, err.to_string()));
                }
                log_statement_timeout(&err);
                send_extended_error(stream, state, &err)?;
            }
        }
        b'C' => match handle_close(state, &frame.body) {
            Ok(()) => write_close_complete(stream)?,
            Err(err) => send_extended_error(stream, state, &err)?,
        },
        b'H' => {
            drop(frame);
            stream.flush()?;
        }
        b'S' => {
            drop(frame);
            match state.finish_implicit_txn() {
                Ok(()) => {
                    state.cancel_slot.reset();
                    flush_param_statuses(stream, state)?;
                    write_ready(stream, state.ready_status())?;
                    stream.flush()?;
                }
                Err(err) => {
                    let code = aborted_sqlstate(state, &err);
                    let msg = format_session_error(state, &err);
                    state.cancel_slot.reset();
                    write_error(stream, code, &msg)?;
                    flush_param_statuses(stream, state)?;
                    write_ready(stream, state.ready_status())?;
                    stream.flush()?;
                }
            }
        }
        // Stray COPY sub-protocol messages outside an active COPY are silently ignored,
        // matching PostgreSQL (`PostgresMain` in `postgres.c`).
        b'd' | b'c' | b'f' => {}
        other => {
            drop(frame);
            state.mark_error();
            state.skip_until_sync = true;
            write_error(
                stream,
                "0A000",
                &format!(
                    "unsupported PostgreSQL wire message {}",
                    format_wire_tag(other)
                ),
            )?;
            flush_param_statuses(stream, state)?;
            stream.flush()?;
        }
    }
    Ok(true)
}

fn dispatch_simple_query(
    stream: &mut ClientStream,
    state: &mut SessionState,
    runtime: &ServerRuntime,
    frame: crate::wire::WireFrame,
) -> io::Result<()> {
    let raw_sql = frame.body.strip_suffix(b"\0").unwrap_or(&frame.body);
    if raw_sql.contains(&0) {
        drop(frame);
        state.mark_error();
        state.cancel_slot.reset();
        write_error(
            stream,
            "22021",
            "invalid byte sequence for encoding \"UTF8\": 0x00",
        )?;
        flush_param_statuses(stream, state)?;
        write_ready(stream, state.ready_status())?;
        stream.flush()?;
        return Ok(());
    }
    match std::str::from_utf8(raw_sql) {
        Ok(sql) => {
            handle_simple_query(stream, state, runtime, sql)?;
            drop(frame);
            state.cancel_slot.reset();
            flush_param_statuses(stream, state)?;
            write_ready(stream, state.ready_status())?;
            stream.flush()?;
        }
        Err(e) => {
            let msg = format!("invalid byte sequence for encoding \"UTF8\": {e}");
            drop(frame);
            state.mark_error();
            state.cancel_slot.reset();
            write_error(stream, "22021", &msg)?;
            flush_param_statuses(stream, state)?;
            write_ready(stream, state.ready_status())?;
            stream.flush()?;
        }
    }
    Ok(())
}

fn send_extended_error(
    stream: &mut ClientStream,
    state: &mut SessionState,
    err: &Error,
) -> io::Result<()> {
    let code = aborted_sqlstate(state, err);
    let msg = format_session_error(state, err);
    state.mark_error();
    state.skip_until_sync = true;
    write_error(stream, code, &msg)?;
    flush_param_statuses(stream, state)?;
    stream.flush()
}

/// Returns `true` when `err` represents an outbound pgwire write failure (including `COPY TO
/// STDOUT`) that may have left the wire stream mid-frame and must terminate the connection
/// (`docs/internals/server-and-security.md`).
pub(super) fn is_fatal_write_err(err: &Error) -> bool {
    matches!(
        err,
        Error::Io(io) if io.op == "pgwire_write" || io.op.starts_with("copy_out_")
    )
}

pub(super) fn log_statement_timeout(err: &Error) {
    if let Error::QueryCancelled {
        kind: kind @ rizzdb_core::CancelKind::StatementTimeout,
        detail,
    } = err
    {
        let reason = detail.as_deref().unwrap_or_else(|| kind.message());
        eprintln!("rizzdb-server event=statement_timeout reason={reason:?}");
    }
}
