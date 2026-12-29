//! `COPY ... FROM STDIN` streaming wire reader and bulk/transactional ingest handler.

use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use rizzdb_core::{Error, Result, Row, Value};
use rizzdb_query::{MemoryReservation, QueryMemoryPool};
use rizzdb_txn::{BulkLoadMode, Engine, OwnedTxn, Session};

use crate::wire::{
    ClientStream, MAX_MESSAGE_LEN, try_drain_message_poll, try_read_message_metered,
    write_command_complete, write_copy_in_response,
};

use super::parse::CopyRecordParser;
use super::{CopySpec, ResolvedCopyTarget, resolve_copy_target};

/// Executes a validated `COPY ... FROM STDIN` over `stream`, streaming `CopyData` chunks directly
/// into `bulk_load_try_with_mode` (`BulkLoadMode::Atomic`) or an active transaction (`OwnedTxn` /
/// `TxnSavepoint`). Any failure or `CopyFail` commits zero rows.
#[allow(clippy::too_many_arguments, clippy::disallowed_methods)]
pub(crate) fn handle_copy_from_stdin(
    stream: &mut ClientStream,
    engine: &Engine,
    session: &mut Session,
    txn: &mut Option<OwnedTxn>,
    spec: &CopySpec,
    shutdown: &AtomicBool,
    frame_timeout: Duration,
    query_pool: Option<&Arc<QueryMemoryPool>>,
    session_pool: &Arc<crate::SessionMemoryPool>,
    statement_timeout: Option<Duration>,
    cancel_flag: &AtomicBool,
    statement: &Arc<rizzdb_query::Statement>,
) -> std::result::Result<(), super::CopyError> {
    if let Some(tx) = txn.as_ref()
        && tx.kind() == rizzdb_txn::TxnKind::ReadOnly
    {
        return Err(Error::ReadOnlyTransaction.into());
    }
    let _entered = txn
        .as_ref()
        .map(|tx| tx.enter_statement(statement.shared()));
    handle_copy_from_stdin_inner(
        stream,
        engine,
        session,
        txn,
        spec,
        shutdown,
        frame_timeout,
        query_pool,
        session_pool,
        statement_timeout,
        cancel_flag,
        statement,
    )
}

#[allow(clippy::too_many_arguments, clippy::disallowed_methods)]
fn handle_copy_from_stdin_inner(
    stream: &mut ClientStream,
    engine: &Engine,
    session: &mut Session,
    txn: &mut Option<OwnedTxn>,
    spec: &CopySpec,
    shutdown: &AtomicBool,
    frame_timeout: Duration,
    query_pool: Option<&Arc<QueryMemoryPool>>,
    session_pool: &Arc<crate::SessionMemoryPool>,
    statement_timeout: Option<Duration>,
    cancel_flag: &AtomicBool,
    statement: &Arc<rizzdb_query::Statement>,
) -> std::result::Result<(), super::CopyError> {
    let target = resolve_copy_target(engine, txn.as_ref(), spec, statement)?;
    let deadline = statement_timeout.map(|d| Instant::now() + d);

    write_copy_in_response(stream, target.target_slots.len())
        .map_err(|e| crate::io_err("pgwire_write", e))?;
    stream
        .flush()
        .map_err(|e| crate::io_err("pgwire_write", e))?;

    let mut wire_iter = CopyWireIter::new(
        stream,
        shutdown,
        frame_timeout,
        spec,
        &target,
        query_pool,
        session_pool,
        deadline,
        cancel_flag,
    );

    let has_fks = !target.def.constraints.foreign_keys.is_empty();

    let insert_with_fks =
        |tx: &mut rizzdb_txn::Txn<'_>, iter: &mut CopyWireIter<'_>| -> Result<usize> {
            let mut count = 0usize;
            let mut fk_validator = rizzdb_query::InsertFkValidator::new(&target.def);
            for row_res in iter {
                let row = row_res?;
                fk_validator.insert_and_check(tx, target.table_id, &target.def, row, query_pool)?;
                count += 1;
            }
            fk_validator.finish(tx, target.table_id, &target.def, query_pool)?;
            Ok(count)
        };

    let result: Result<usize> = if let Some(tx) = txn.as_mut() {
        let sp = tx.savepoint();
        match insert_with_fks(tx, &mut wire_iter) {
            Ok(count) => {
                tx.release_savepoint(sp);
                Ok(count)
            }
            Err(err) => {
                tx.rollback_to(sp);
                Err(err)
            }
        }
    } else if !has_fks
        && target.volatile_default_cols.is_empty()
        && engine.can_direct_bulk_load(target.table_id)
    {
        // Buffer a small prefix first so empty or small unprivileged `COPY` streams commit
        // via a normal transaction without triggering a flushing checkpoint or manifest rewrite.
        // Only streams exceeding the threshold enter direct-run bulk load (whose staging now runs
        // without holding `checkpoint_run` across client TCP I/O).
        const DIRECT_BULK_MIN_ROWS: usize = 4_096;
        const DIRECT_BULK_MIN_BYTES: usize = 1024 * 1024;
        let mut prefix: Vec<Row> = Vec::new();
        let mut prefix_bytes = 0usize;
        let mut prefix_res: Option<MemoryReservation> = None;
        let mut hit_threshold = false;
        let mut prefix_err: Option<Error> = None;
        for row_res in &mut wire_iter {
            match row_res {
                Ok(row) => {
                    prefix_bytes = prefix_bytes.saturating_add(estimate_row_bytes(&row));
                    if let Some(pool) = query_pool {
                        let r = match prefix_res.as_mut() {
                            Some(res) => res.resize(prefix_bytes),
                            None => pool.reserve(prefix_bytes).map(|res| {
                                prefix_res = Some(res);
                            }),
                        };
                        if let Err(err) = r {
                            prefix_err = Some(err);
                            break;
                        }
                    }
                    prefix.push(row);
                    if prefix.len() >= DIRECT_BULK_MIN_ROWS || prefix_bytes >= DIRECT_BULK_MIN_BYTES
                    {
                        hit_threshold = true;
                        break;
                    }
                }
                Err(err) => {
                    prefix_err = Some(err);
                    break;
                }
            }
        }
        if let Some(err) = prefix_err {
            Err(err)
        } else if !hit_threshold {
            if prefix.is_empty() {
                Ok(0)
            } else {
                let mut tx = session.begin()?;
                let stmt_res = {
                    let _stmt_guard = tx.enter_statement(statement.shared());
                    if !tx.table_schema_unchanged_since(target.table_id, target.catalog_version) {
                        Err(Error::SchemaChanged {
                            table: target.table_id,
                        })
                    } else {
                        let count = prefix.len();
                        let mut insert_err = None;
                        for row in prefix {
                            if let Err(err) = tx.insert(target.table_id, row) {
                                insert_err = Some(err);
                                break;
                            }
                        }
                        match insert_err {
                            Some(err) => Err(err),
                            None => Ok(count),
                        }
                    }
                };
                drop(prefix_res);
                match stmt_res {
                    Err(err) => {
                        drop(tx);
                        Err(err)
                    }
                    Ok(count) => {
                        tx.commit()?;
                        Ok(count)
                    }
                }
            }
        } else {
            // Meter the bounded primary-key sort buffer under QueryMemoryPool and pass a
            // cooperative cancel/timeout hook into external key sorting and merging.
            let (key_buf_cap, key_buf_res) = match query_pool {
                Some(pool) => {
                    let cap = (pool.limit() / 4).clamp(256 * 1024, 16 * 1024 * 1024);
                    match pool.reserve(cap) {
                        Ok(res) => (Some(cap), Ok(Some(res))),
                        Err(err) => (None, Err(err)),
                    }
                }
                None => (None, Ok(None)),
            };
            let res = match key_buf_res {
                Err(err) => Err(err),
                Ok(_key_buf_guard) => {
                    let check_cancel = || -> Result<()> {
                        if shutdown.load(Ordering::Acquire) {
                            return Err(Error::QueryCancelled {
                                kind: rizzdb_core::CancelKind::Shutdown,
                                reason: "server shutting down".to_owned(),
                            });
                        }
                        if cancel_flag.load(Ordering::Acquire) {
                            return Err(Error::QueryCancelled {
                                kind: rizzdb_core::CancelKind::UserRequest,
                                reason: "canceling statement due to user request".to_owned(),
                            });
                        }
                        if let Some(dl) = deadline
                            && Instant::now() >= dl
                        {
                            return Err(Error::QueryCancelled {
                                kind: rizzdb_core::CancelKind::StatementTimeout,
                                reason: "canceling statement due to statement timeout".to_owned(),
                            });
                        }
                        Ok(())
                    };
                    let chained = prefix.into_iter().map(Ok).chain(&mut wire_iter);
                    engine
                        .bulk_load_try_with_mode_bounded(
                            target.table_id,
                            Some(target.catalog_version),
                            key_buf_cap,
                            Some(&check_cancel),
                            chained,
                            BulkLoadMode::Atomic,
                        )
                        .map(|r| r.rows)
                }
            };
            drop(prefix_res);
            res
        }
    } else {
        match session.begin() {
            Err(err) => Err(err),
            Ok(mut tx) => {
                let stmt_res = {
                    let _stmt_guard = tx.enter_statement(statement.shared());
                    if !tx.table_schema_unchanged_since(target.table_id, target.catalog_version) {
                        Err(Error::SchemaChanged {
                            table: target.table_id,
                        })
                    } else {
                        insert_with_fks(&mut tx, &mut wire_iter)
                    }
                };
                match stmt_res {
                    Ok(count) => {
                        tx.commit()?;
                        Ok(count)
                    }
                    Err(err) => {
                        drop(tx);
                        Err(err)
                    }
                }
            }
        }
    };

    // Keep the PostgreSQL v3.0 connection synchronized by releasing parser buffers and draining
    // any remaining CopyData frames until CopyDone ('c') or CopyFail ('f') before ErrorResponse.
    // If the wire stream could not be cleanly synchronized (timeout, cancellation, framing error),
    // return a typed connection-fatal `CopyError::Desync` carrying the original error (`ADR-0125`).
    if let Err(err) = result {
        if !wire_iter.drain_until_done() {
            return Err(super::CopyError::Desync(Box::new(err)));
        }
        return Err(super::CopyError::Engine(err));
    }

    let count = result?;
    write_command_complete(stream, &format!("COPY {count}"))
        .map_err(|e| super::CopyError::Engine(crate::io_err("pgwire_write", e)))
}

struct CopyWireIter<'a> {
    stream: &'a mut ClientStream,
    shutdown: &'a AtomicBool,
    frame_timeout: Duration,
    parser: CopyRecordParser,
    target: &'a ResolvedCopyTarget,
    session_pool: &'a Arc<crate::SessionMemoryPool>,
    deadline: Option<Instant>,
    cancel_flag: &'a AtomicBool,
    done_on_wire: bool,
    emitted_error: bool,
}

impl<'a> CopyWireIter<'a> {
    #[allow(clippy::too_many_arguments)]
    fn new(
        stream: &'a mut ClientStream,
        shutdown: &'a AtomicBool,
        frame_timeout: Duration,
        spec: &CopySpec,
        target: &'a ResolvedCopyTarget,
        query_pool: Option<&'a Arc<QueryMemoryPool>>,
        session_pool: &'a Arc<crate::SessionMemoryPool>,
        deadline: Option<Instant>,
        cancel_flag: &'a AtomicBool,
    ) -> Self {
        Self {
            stream,
            shutdown,
            frame_timeout,
            parser: CopyRecordParser::new(spec, query_pool),
            target,
            session_pool,
            deadline,
            cancel_flag,
            done_on_wire: false,
            emitted_error: false,
        }
    }

    #[allow(clippy::disallowed_methods)]
    fn check_cancelled(&self) -> Result<()> {
        if self.shutdown.load(Ordering::Acquire) {
            return Err(Error::QueryCancelled {
                kind: rizzdb_core::CancelKind::Shutdown,
                reason: "server shutting down during COPY".to_owned(),
            });
        }
        if self.cancel_flag.load(Ordering::Acquire) {
            return Err(Error::QueryCancelled {
                kind: rizzdb_core::CancelKind::UserRequest,
                reason: "statement cancelled".to_owned(),
            });
        }
        if let Some(deadline) = self.deadline
            && Instant::now() >= deadline
        {
            return Err(Error::QueryCancelled {
                kind: rizzdb_core::CancelKind::StatementTimeout,
                reason: "statement timeout exceeded".to_owned(),
            });
        }
        Ok(())
    }

    /// Releases parser buffers and drains remaining COPY frames until `CopyDone` (`'c'`) or
    /// `CopyFail` (`'f'`). Returns `true` only if the wire stream reached a clean COPY terminator.
    #[allow(clippy::disallowed_methods)]
    fn drain_until_done(&mut self) -> bool {
        self.parser.clear();
        if self.done_on_wire {
            return true;
        }
        // Do not block a cancelled or already timed-out session waiting for a peer that stopped
        // sending `CopyDone`; let the caller close the connection immediately.
        if self.shutdown.load(Ordering::Acquire)
            || self.cancel_flag.load(Ordering::Acquire)
            || self.deadline.is_some_and(|d| Instant::now() >= d)
        {
            return false;
        }
        let max_drain = self.frame_timeout.min(Duration::from_secs(5));
        let now = Instant::now();
        let drain_deadline = match self.deadline {
            Some(d) => d.min(now + max_drain),
            None => now + max_drain,
        };
        while !self.done_on_wire {
            if self.shutdown.load(Ordering::Acquire)
                || self.cancel_flag.load(Ordering::Acquire)
                || Instant::now() >= drain_deadline
            {
                return false;
            }
            let rem = drain_deadline.saturating_duration_since(Instant::now());
            match try_drain_message_poll(
                self.stream,
                self.shutdown,
                None,
                Some(drain_deadline),
                MAX_MESSAGE_LEN,
                rem.max(Duration::from_millis(1)),
            ) {
                Ok(Some(b'd' | b'H' | b'S')) => continue,
                Ok(Some(b'c' | b'f')) => {
                    self.done_on_wire = true;
                    return true;
                }
                Ok(None) => continue,
                _ => return false,
            }
        }
        true
    }
}

impl Iterator for CopyWireIter<'_> {
    type Item = Result<Row>;

    #[allow(clippy::disallowed_methods)]
    fn next(&mut self) -> Option<Self::Item> {
        if self.emitted_error {
            return None;
        }
        if let Err(e) = self.check_cancelled() {
            self.emitted_error = true;
            return Some(Err(e));
        }
        loop {
            match self.parser.next_row(self.target, self.done_on_wire) {
                Ok(Some(row)) => {
                    self.parser.reconcile_memory();
                    return Some(Ok(row));
                }
                Err(e) => {
                    self.emitted_error = true;
                    return Some(Err(e));
                }
                Ok(None) => {
                    self.parser.reconcile_memory();
                    if self.done_on_wire {
                        return None;
                    }
                }
            }
            let wait_start = Instant::now();
            loop {
                if let Err(e) = self.check_cancelled() {
                    self.emitted_error = true;
                    return Some(Err(e));
                }
                let read_timeout = match self.deadline {
                    Some(d) => self.frame_timeout.min(
                        d.saturating_duration_since(Instant::now())
                            .max(Duration::from_millis(1)),
                    ),
                    None => self.frame_timeout,
                };
                let poll_deadline = Some(
                    (wait_start + self.frame_timeout)
                        .min(Instant::now() + read_timeout.min(Duration::from_millis(250))),
                );
                match try_read_message_metered(
                    self.stream,
                    self.shutdown,
                    None,
                    poll_deadline,
                    MAX_MESSAGE_LEN,
                    read_timeout,
                    Some(self.session_pool),
                ) {
                    Ok(Some(frame)) => {
                        if let Some(oom) = frame.oom {
                            if matches!(frame.tag, b'c' | b'f') {
                                self.done_on_wire = true;
                            }
                            self.emitted_error = true;
                            return Some(Err(oom));
                        }
                        match frame.tag {
                            b'd' => {
                                let res = self.parser.push_chunk(&frame.body);
                                drop(frame);
                                if let Err(e) = res {
                                    self.emitted_error = true;
                                    return Some(Err(e));
                                }
                                break;
                            }
                            b'c' => {
                                self.done_on_wire = true;
                                break;
                            }
                            b'f' => {
                                self.done_on_wire = true;
                                self.emitted_error = true;
                                let body = frame.body;
                                let end = body.iter().position(|&b| b == 0).unwrap_or(body.len());
                                let reason = match std::str::from_utf8(&body[..end]) {
                                    Ok(s) => s.to_owned(),
                                    Err(_) => {
                                        return Some(Err(Error::InvalidEncoding {
                                            message:
                                                "invalid byte sequence for encoding \"UTF8\" in CopyFail"
                                                    .to_owned(),
                                        }));
                                    }
                                };
                                return Some(Err(Error::QueryCancelled {
                                    kind: rizzdb_core::CancelKind::UserRequest,
                                    reason: if reason.is_empty() {
                                        "COPY from stdin failed".to_owned()
                                    } else {
                                        format!("COPY from stdin failed: {reason}")
                                    },
                                }));
                            }
                            b'H' | b'S' => continue,
                            tag => {
                                self.emitted_error = true;
                                return Some(Err(Error::InvalidQuery {
                                    kind: rizzdb_core::QueryErrorKind::Syntax,
                                    message: format!(
                                        "unexpected wire message {} during COPY FROM STDIN",
                                        crate::wire::format_wire_tag(tag)
                                    ),
                                }));
                            }
                        }
                    }
                    Ok(None) => {
                        if let Err(e) = self.check_cancelled() {
                            self.emitted_error = true;
                            return Some(Err(e));
                        }
                        if wait_start.elapsed() >= self.frame_timeout {
                            self.emitted_error = true;
                            return Some(Err(Error::QueryCancelled {
                                kind: rizzdb_core::CancelKind::UserRequest,
                                reason: "COPY FROM STDIN read timeout".to_owned(),
                            }));
                        }
                        continue;
                    }
                    Err(e) => {
                        self.emitted_error = true;
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                        ) && let Err(cancel_err) = self.check_cancelled()
                        {
                            return Some(Err(cancel_err));
                        }
                        return Some(Err(crate::io_err("copy_read", e)));
                    }
                }
            }
        }
    }
}

pub(crate) fn estimate_value_bytes(val: &Value) -> usize {
    std::mem::size_of::<Value>().saturating_add(val.heap_bytes())
}

fn estimate_row_bytes(row: &Row) -> usize {
    std::mem::size_of::<Row>() + row.values().iter().map(estimate_value_bytes).sum::<usize>()
}
