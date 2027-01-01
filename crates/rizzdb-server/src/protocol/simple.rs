//! Simple Query execution, streaming `SELECT`, `COPY FROM STDIN`, and statement helpers (`ADR-0110`).

use std::io::{self, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use rizzdb_core::{DataType, Error, Result, Value};
use rizzdb_query::{
    PreparedSql, ResultSet, SqlResult, estimate_result_set_bytes, split_sql_statements,
};

use super::conn::{is_fatal_write_err, log_statement_timeout};
use super::control::{execute_control, parse_control_command};
use super::session::{ControlCommand, PortalResult, SessionState};
use crate::ServerRuntime;
use crate::poll_io::is_peer_disconnected;
use crate::wire::{
    ClientStream, effective_result_format, sqlstate, write_command_complete, write_empty_query,
    write_error, write_fatal, write_notice, write_param_status, write_row_description,
    write_row_view,
};

pub(super) fn check_not_aborted(state: &SessionState, is_rollback_or_commit: bool) -> Result<()> {
    state.sql.check_not_aborted(is_rollback_or_commit)
}

pub(super) fn aborted_sqlstate(state: &SessionState, err: &Error) -> &'static str {
    if let Error::QueryCancelled { kind, .. } = err {
        if state.cancel_slot.reason() == crate::CancelReason::MemoryPressure {
            return crate::CancelReason::MemoryPressure.sqlstate();
        }
        return kind.sqlstate();
    }
    sqlstate(err)
}

pub(super) fn format_session_error(state: &SessionState, err: &Error) -> String {
    if let Error::QueryCancelled { kind, .. } = err
        && (state.cancel_slot.reason() == crate::CancelReason::MemoryPressure
            || *kind == rizzdb_core::CancelKind::MemoryPressure)
    {
        return crate::CancelReason::MemoryPressure.message().to_owned();
    }
    err.to_string()
}

/// Computes `(sqlstate, message)` for a connection-fatal `COPY FROM STDIN` wire desynchronization
/// directly from the preserved underlying [`Error`] (`ADR-0125`).
pub(super) fn copy_desync_response(state: &SessionState, cause: &Error) -> (&'static str, String) {
    if state.cancel_slot.reason() == crate::CancelReason::MemoryPressure {
        return (
            crate::CancelReason::MemoryPressure.sqlstate(),
            crate::CancelReason::MemoryPressure.message().to_owned(),
        );
    }
    let code = if matches!(cause, Error::Io(_)) && state.cancel_slot.is_set() {
        state.cancel_slot.reason().sqlstate()
    } else {
        aborted_sqlstate(state, cause)
    };
    (code, format_session_error(state, cause))
}

pub(super) fn flush_param_statuses(
    stream: &mut ClientStream,
    state: &mut SessionState,
) -> io::Result<()> {
    for (k, v) in state.sql.gucs_mut().take_param_statuses() {
        write_param_status(stream, k, &v)?;
    }
    Ok(())
}

pub(super) fn handle_simple_query(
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
            let msg = format_session_error(state, &err);
            write_error(stream, code, &msg)?;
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
            Err(crate::copy::CopyError::Engine(
                state.cancel_slot.reason().to_error(),
            ))
        } else {
            execute_simple_statement(stream, state, runtime, stmt, is_multi)
        };
        if let Err(copy_err) = step_res {
            let err = match copy_err {
                crate::copy::CopyError::Desync(cause) => {
                    let (code, msg) = copy_desync_response(state, &cause);
                    let _ = write_fatal(stream, code, &msg);
                    let _ = stream.flush();
                    return Err(io::Error::new(io::ErrorKind::BrokenPipe, cause.to_string()));
                }
                crate::copy::CopyError::Engine(err) => err,
            };
            if is_fatal_write_err(&err) || stream.is_broken() {
                if stream.statement_timed_out() {
                    eprintln!("rizzdb-server event=statement_timeout reason={err:?}");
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
            let code = aborted_sqlstate(state, &err);
            let msg = format_session_error(state, &err);
            state.mark_error();
            write_error(stream, code, &msg)?;
            failed = true;
            break;
        }
    }
    if !failed
        && state.in_implicit_transaction()
        && let Err(err) = state.finish_implicit_txn()
    {
        let code = aborted_sqlstate(state, &err);
        let msg = format_session_error(state, &err);
        write_error(stream, code, &msg)?;
    }
    Ok(())
}

fn execute_simple_statement(
    stream: &mut ClientStream,
    state: &mut SessionState,
    runtime: &ServerRuntime,
    stmt: &str,
    is_multi: bool,
) -> std::result::Result<(), crate::copy::CopyError> {
    let trimmed = stmt.trim();
    if let Some(cmd) = parse_control_command(trimmed)? {
        if !cmd.bypasses_memory_pressure() {
            runtime.pressure.admit_query()?;
        }
        if let ControlCommand::Copy(spec) = cmd {
            check_not_aborted(state, false)?;
            state.sql.ensure_implicit(is_multi)?;
            let stmt_deadline = crate::clock::opt_deadline(state.effective_statement_timeout());
            return run_copy_from_stdin(stream, state, &spec, stmt_deadline);
        }
        let deadline = crate::clock::opt_deadline(state.effective_statement_timeout());
        if let ControlCommand::Execute(exec) = cmd {
            check_not_aborted(state, false)?;
            match super::prepared::resolve_sql_execute(state, &exec, deadline)? {
                super::prepared::ResolvedExecute::Sql {
                    prepared,
                    params,
                    expected_shape,
                } => {
                    if prepared.is_select() && !prepared.is_locking_select() {
                        return stream_prepared_select(
                            stream,
                            state,
                            &prepared,
                            &params,
                            &[],
                            true,
                            expected_shape.as_deref(),
                            is_multi,
                        )
                        .map_err(Into::into);
                    }
                    let res = execute_prepared_sql(
                        state,
                        &prepared,
                        &params,
                        &[],
                        is_multi,
                        is_multi,
                        deadline,
                    )?;
                    if let PortalResult::Rows { rs, .. } = &res {
                        check_described_shape(expected_shape.as_deref(), rs.columns())?;
                    }
                    return emit_portal_result_all(
                        stream,
                        &mut state.row_scratch,
                        state.sql.gucs().time_zone(),
                        Arc::clone(&state.cancel_flag),
                        deadline,
                        res,
                    )
                    .map_err(Into::into);
                }
                super::prepared::ResolvedExecute::Control(inner_cmd) => {
                    let res = execute_control(
                        state,
                        runtime,
                        &inner_cmd,
                        &[],
                        is_multi,
                        is_multi,
                        deadline,
                    )?;
                    return emit_portal_result_all(
                        stream,
                        &mut state.row_scratch,
                        state.sql.gucs().time_zone(),
                        Arc::clone(&state.cancel_flag),
                        deadline,
                        res,
                    )
                    .map_err(Into::into);
                }
                super::prepared::ResolvedExecute::Empty => {
                    return emit_portal_result_all(
                        stream,
                        &mut state.row_scratch,
                        state.sql.gucs().time_zone(),
                        Arc::clone(&state.cancel_flag),
                        deadline,
                        PortalResult::Empty,
                    )
                    .map_err(Into::into);
                }
            }
        }
        let res = execute_control(state, runtime, &cmd, &[], is_multi, is_multi, deadline)?;
        return emit_portal_result_all(
            stream,
            &mut state.row_scratch,
            state.sql.gucs().time_zone(),
            Arc::clone(&state.cancel_flag),
            deadline,
            res,
        )
        .map_err(Into::into);
    }
    check_not_aborted(state, false)?;
    runtime.pressure.admit_query()?;
    let pre_parse_bytes = trimmed.len();
    let _pre_parse_mem = match &state.query_pool {
        Some(pool) if pre_parse_bytes > 0 => Some(pool.reserve(pre_parse_bytes)?),
        _ => None,
    };
    let deadline = crate::clock::opt_deadline(state.effective_statement_timeout());
    let prepared = rizzdb_query::prepare_sql_with(trimmed, &session_statement(state, deadline))?;
    let ast_extra_bytes = prepared
        .estimated_ast_bytes()
        .saturating_sub(pre_parse_bytes);
    let _ast_mem = match &state.query_pool {
        Some(pool) if ast_extra_bytes > 0 => Some(pool.reserve(ast_extra_bytes)?),
        _ => None,
    };
    if prepared.is_select() && !prepared.is_locking_select() {
        return stream_prepared_select(stream, state, &prepared, &[], &[], true, None, is_multi)
            .map_err(Into::into);
    }
    let res = execute_prepared_sql(state, &prepared, &[], &[], is_multi, is_multi, deadline)?;
    emit_portal_result_all(
        stream,
        &mut state.row_scratch,
        state.sql.gucs().time_zone(),
        Arc::clone(&state.cancel_flag),
        deadline,
        res,
    )
    .map_err(Into::into)
}

/// The context of one statement of the session (ADR-0080): its memory pool, the session's
/// cancel flag, the statement deadline and the client's disconnect.
pub(super) fn session_statement(
    state: &SessionState,
    deadline: Option<Instant>,
) -> Arc<rizzdb_query::Statement> {
    rizzdb_query::Statement::new()
        .metered(state.query_pool.as_ref())
        .with_deadline(deadline)
        .with_cancel_flag(Arc::clone(&state.cancel_flag))
        .with_disconnect_check(build_disconnect_hook(state))
        .with_search_path(rizzdb_query::parse_search_path(
            state.sql.gucs().search_path(),
        ))
        .with_time_zone(state.sql.gucs().time_zone().clone())
        .with_read_only(state.sql.gucs().effective_transaction_read_only())
        .with_seq_state(Arc::clone(state.sql.seq_state()))
        .into_arc()
}

pub(super) fn build_disconnect_hook(state: &SessionState) -> Option<rizzdb_query::DisconnectCheck> {
    build_disconnect_hook_parts(Arc::clone(&state.shutdown), state.disconnect_tcp.clone())
}

fn build_disconnect_hook_parts(
    shutdown: Arc<AtomicBool>,
    disconnect_tcp: Option<Arc<TcpStream>>,
) -> Option<rizzdb_query::DisconnectCheck> {
    Some(Box::new(move || {
        if shutdown.load(Ordering::Relaxed) {
            return true;
        }
        disconnect_tcp.as_deref().is_some_and(is_peer_disconnected)
    }))
}

/// Streams a prepared `SELECT` directly into `stream` one `ResultBatch` at a time, writing
/// `DataRow` frames incrementally through `ClientStream`'s bounded write buffer instead of
/// materializing the full result set in RAM.
/// Fails when a portal's rows no longer have the column types its `Describe` sent, as after DDL
/// on the same connection between `Describe` and `Execute` (PostgreSQL: "cached plan must not
/// change result type", SQLSTATE 0A000): the client decodes each value by the described type.
pub(super) fn check_described_shape(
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

#[allow(clippy::too_many_arguments)]
pub(super) fn stream_prepared_select(
    stream: &mut ClientStream,
    state: &mut SessionState,
    prepared: &PreparedSql,
    params: &[Value],
    result_formats: &[i16],
    send_row_description: bool,
    described: Option<&[DataType]>,
    implicit_eligible: bool,
) -> Result<()> {
    check_not_aborted(state, false)?;
    state.sql.ensure_implicit(implicit_eligible)?;
    // Mark the snapshot used BEFORE streaming row 0 so a subsequent lock-wait conflict in the same
    // transaction can never advance the snapshot past rows already sent to the client (ADR-0082).
    state.sql.mark_snapshot_used();
    let deadline = crate::clock::opt_deadline(state.effective_statement_timeout());
    let cancel_flag = Arc::clone(&state.cancel_flag);
    let statement = session_statement(state, deadline);
    let _active_query = state.pressure.enter_query(
        state.pid,
        state.cancel_slot.clone(),
        Arc::clone(&statement),
        0,
    );

    let SessionState {
        engine,
        sql,
        row_scratch,
        ..
    } = state;

    let mut formats: Vec<i16> = Vec::new();
    let run_res = {
        let mut guarded = CancelFlagGuard::new(stream, Arc::clone(&cancel_flag), deadline);
        let stream: &mut ClientStream = &mut guarded;
        let mut run_with_tx = |tx: &rizzdb_txn::Txn<'_>| -> Result<usize> {
            let enums = crate::wire::EnumSnapshot::from_txn(tx);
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
                            write_row_view(
                                stream,
                                row,
                                &formats,
                                statement.time_zone(),
                                &|id| enums.get(id),
                                row_scratch,
                            )
                            .map_err(|e| crate::io_err("pgwire_write", e))?;
                        }
                    }
                }
                Ok(())
            };
            statement.run(tx, || prepared.stream_query(tx, params, sink))
        };
        if let Some(tx) = sql.txn() {
            run_with_tx(tx)
        } else {
            let ro = engine.begin_read_only();
            run_with_tx(&ro)
        }
    };
    let row_count = run_res?;
    write_command_complete(stream, &prepared.command_tag(Some(row_count)))
        .map_err(|e| crate::io_err("pgwire_write", e))
}

pub(super) fn run_copy_from_stdin(
    stream: &mut ClientStream,
    state: &mut SessionState,
    spec: &crate::copy::CopySpec,
    deadline: Option<Instant>,
) -> std::result::Result<(), crate::copy::CopyError> {
    // Both COPY FROM STDIN (writes/snapshot reads) and COPY TO STDOUT (streaming rows) pin the
    // active transaction's snapshot BEFORE reading or emitting row 0 so a later lock-wait conflict
    // cannot silently wipe COPY rows or advance the snapshot (ADR-0082).
    state.sql.mark_snapshot_used();
    let pool = state.query_pool.clone();
    let session_pool = Arc::clone(&state.session_pool);
    let cancel_flag = Arc::clone(&state.cancel_flag);
    let statement = session_statement(state, deadline);
    let _active_query = state.pressure.enter_query(
        state.pid,
        state.cancel_slot.clone(),
        Arc::clone(&statement),
        0,
    );
    let shutdown = Arc::clone(&state.shutdown);
    let frame_timeout = state.frame_timeout;
    let statement_timeout = state.effective_statement_timeout();
    let SessionState {
        engine,
        session,
        sql,
        ..
    } = state;
    let mut guarded = CancelFlagGuard::new(stream, Arc::clone(&cancel_flag), deadline);
    let stream: &mut ClientStream = &mut guarded;
    statement.check_now()?;
    match spec.direction {
        crate::copy::CopyDirection::FromStdin => {
            if statement.is_read_only() {
                return Err(Error::ReadOnlyTransaction.into());
            }
            crate::copy::handle_copy_from_stdin(
                stream,
                engine,
                session,
                sql.txn_slot_mut(),
                spec,
                &shutdown,
                frame_timeout,
                pool.as_ref(),
                &session_pool,
                statement_timeout,
                &cancel_flag,
                &statement,
            )?;
        }
        crate::copy::CopyDirection::ToStdout => {
            crate::copy::handle_copy_to_stdout(stream, engine, sql.txn(), spec, &statement)?;
        }
    }
    statement.finish()?;
    Ok(())
}

/// RAII guard that attaches a query cancel flag and statement deadline to `ClientStream` and
/// guarantees clearing both on normal exit, early `?`, or panic unwind.
pub(super) struct CancelFlagGuard<'a>(&'a mut ClientStream);

impl<'a> CancelFlagGuard<'a> {
    pub(super) fn new(
        stream: &'a mut ClientStream,
        flag: Arc<AtomicBool>,
        deadline: Option<Instant>,
    ) -> Self {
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

pub(super) fn execute_prepared_sql(
    state: &mut SessionState,
    prepared: &PreparedSql,
    params: &[Value],
    result_formats: &[i16],
    implicit_eligible: bool,
    in_multi_simple: bool,
    deadline: Option<Instant>,
) -> Result<PortalResult> {
    check_not_aborted(state, false)?;
    if prepared.is_maintenance() {
        rizzdb_query::check_maintenance_allowed(state.allow_maintenance)?;
    }
    if prepared.is_maintenance() && (state.in_transaction() || in_multi_simple) {
        return Err(Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::ActiveSqlTransaction,
            message: "CHECKPOINT and COMPACT cannot run inside a transaction block".to_owned(),
        });
    }
    let query_pool = state.query_pool.clone();
    let cancel_flag = Arc::clone(&state.cancel_flag);
    let cancel_slot = state.cancel_slot.clone();
    let pressure = Arc::clone(&state.pressure);
    let pid = state.pid;
    let shutdown = Arc::clone(&state.shutdown);
    let disconnect_tcp = state.disconnect_tcp.clone();
    let mut active_query: Option<crate::pressure::ActiveQueryGuard> = None;
    let (sql_res, winning_stmt) =
        state
            .sql
            .execute_prepared(prepared, params, implicit_eligible, |gucs, seq_state| {
                let stmt = rizzdb_query::Statement::new()
                    .metered(query_pool.as_ref())
                    .with_deadline(deadline)
                    .with_cancel_flag(Arc::clone(&cancel_flag))
                    .with_disconnect_check(build_disconnect_hook_parts(
                        Arc::clone(&shutdown),
                        disconnect_tcp.clone(),
                    ))
                    .with_search_path(rizzdb_query::parse_search_path(gucs.search_path()))
                    .with_time_zone(gucs.time_zone().clone())
                    .with_read_only(gucs.effective_transaction_read_only())
                    .with_seq_state(Arc::clone(seq_state))
                    .into_arc();
                // Drop any guard from a prior WriteConflict attempt BEFORE entering a new
                // `QueryAllocScope` so thread-local LIFO stack restoration never leaks or clears
                // the retry's active attribution scope.
                active_query = None;
                active_query =
                    Some(pressure.enter_query(pid, cancel_slot.clone(), Arc::clone(&stmt), 0));
                stmt
            })?;
    drop(active_query);
    let result_mem = winning_stmt.keep(sql_result_keep_bytes(&sql_res))?;
    Ok(match sql_res {
        SqlResult::Query(rs) => {
            let enums =
                crate::wire::EnumSnapshot::from_txn_or_engine(state.sql.txn(), &state.engine);
            let fmts = resolve_result_formats(rs.columns(), result_formats);
            let tag = prepared.command_tag(Some(rs.row_count()));
            PortalResult::Rows {
                rs,
                formats: fmts,
                cursor: 0,
                tag,
                enums,
                mem: result_mem,
                session_mem: None,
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
                enums: Default::default(),
                mem: result_mem,
                session_mem: None,
            }
        }
        SqlResult::Affected(n) => PortalResult::command(prepared.command_tag(Some(n))),
        SqlResult::Ddl => PortalResult::command(prepared.command_tag(None)),
    })
}

/// Checks user cancellation and statement timeout at a clean `DataRow` frame boundary so an
/// actively reading client receives SQLSTATE `57014` (`ErrorResponse`) and keeps its connection
/// usable instead of suffering a mid-frame socket close.
pub(super) fn check_frame_cancel_or_timeout(
    cancel_flag: &AtomicBool,
    deadline: Option<Instant>,
    row_idx: usize,
) -> Result<()> {
    if cancel_flag.load(Ordering::Acquire) {
        return Err(Error::cancelled(rizzdb_core::CancelKind::UserRequest));
    }
    if row_idx & 63 == 0
        && let Some(dl) = deadline
        && crate::clock::now() >= dl
    {
        return Err(Error::cancelled(rizzdb_core::CancelKind::StatementTimeout));
    }
    Ok(())
}

pub(super) fn emit_portal_result_all(
    stream: &mut ClientStream,
    row_scratch: &mut Vec<u8>,
    tz: &rizzdb_core::TimeZone,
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
            enums,
            mem: _mem,
            ..
        } => {
            let mut guarded = CancelFlagGuard::new(stream, Arc::clone(&cancel_flag), deadline);
            write_row_description(&mut *guarded, rs.columns(), &formats)
                .map_err(|e| crate::io_err("pgwire_write", e))?;
            for (idx, row) in rs.rows().enumerate() {
                check_frame_cancel_or_timeout(&cancel_flag, deadline, idx)?;
                write_row_view(
                    &mut *guarded,
                    row,
                    &formats,
                    tz,
                    &|id| enums.get(id),
                    row_scratch,
                )
                .map_err(|e| crate::io_err("pgwire_write", e))?;
            }
            write_command_complete(&mut *guarded, &tag)
                .map_err(|e| crate::io_err("pgwire_write", e))
        }
        PortalResult::Completed { .. } | PortalResult::Streaming(_) => {
            write_command_complete(stream, "SELECT 0").map_err(|e| crate::io_err("pgwire_write", e))
        }
    }
}

pub(super) fn resolve_result_formats(cols: &[(String, DataType)], requested: &[i16]) -> Vec<i16> {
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

const MAX_STATEMENTS_PER_SIMPLE_QUERY: usize = 4_096;

/// Splits a SQL string on top-level `;` via the shared `rizzdb-sql` scanner (`docs/internals/server-and-security.md`).
pub(super) fn split_statements(sql: &str) -> Result<Vec<&str>> {
    split_sql_statements(sql, MAX_STATEMENTS_PER_SIMPLE_QUERY)
}
