//! Demand-driven pull-based streaming portals for `Execute(max_rows > 0)` (`ADR-0112`).
//!
//! Grounded in PostgreSQL's `PORTAL_ONE_SELECT` / `PortalRunSelect` strategy
//! (`refs/postgres/src/backend/tcop/pquery.c`): a read-only `SELECT` portal on a clean snapshot
//! streams columnar batches lazily on demand without materializing the full result set, slicing
//! exact `max_rows` per `Execute` without peeking ahead past `max_rows`.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use rizzdb_core::{DataType, Error, Result, ResultBatch, Value};
use rizzdb_query::{MemoryReservation, PreparedSql, QueryMemoryPool, StreamItem};
use rizzdb_txn::OwnedTxn;

use crate::wire::{ClientStream, write_command_complete, write_row_view};

use super::simple::{
    CancelFlagGuard, check_described_shape, check_frame_cancel_or_timeout, resolve_result_formats,
};

/// Maximum concurrent streaming portals per connection before falling back to metered
/// materialization (`ADR-0112`).
pub(super) const MAX_STREAMING_PORTALS_PER_CONN: usize = 4;

enum ProducerItem {
    Columns(Vec<(String, DataType)>),
    Batch(ResultBatch),
    Done,
    Err(Error),
}

struct ChannelInner {
    demand: bool,
    item: Option<ProducerItem>,
    closed: bool,
}

struct PortalChannel {
    state: Mutex<ChannelInner>,
    cvar: Condvar,
}

impl PortalChannel {
    fn new() -> Self {
        Self {
            // lock: leaf — single-item rendezvous channel state
            state: Mutex::new(ChannelInner {
                demand: false,
                item: None,
                closed: false,
            }),
            cvar: Condvar::new(),
        }
    }

    /// Delivers `item` to the consumer and parks until the consumer requests the next item (or
    /// closes the portal), preventing speculative execution ahead of `max_rows`.
    fn push_and_wait(&self, item: ProducerItem) -> Result<()> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while !guard.closed && guard.item.is_some() {
            guard = self.cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
        if guard.closed {
            return Err(Error::QueryCancelled {
                reason: "portal closed".to_owned(),
            });
        }
        guard.item = Some(item);
        guard.demand = false;
        self.cvar.notify_all();
        // Wait for the consumer to request the NEXT item before returning to `stream_query`.
        while !guard.closed && !guard.demand {
            guard = self.cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
        if guard.closed {
            return Err(Error::QueryCancelled {
                reason: "portal closed".to_owned(),
            });
        }
        Ok(())
    }

    /// Delivers a terminal item (`Done` or `Err`) without waiting for further demand.
    fn finish(&self, item: ProducerItem) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while !guard.closed && guard.item.is_some() {
            guard = self.cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
        if !guard.closed {
            guard.item = Some(item);
            self.cvar.notify_all();
        }
    }

    #[allow(clippy::disallowed_methods)] // wall-clock deadline check at network boundary
    fn pull_next(
        &self,
        portal_slot: &crate::CancelSlot,
        conn_cancel: &AtomicBool,
        shutdown: &AtomicBool,
        deadline: Option<Instant>,
    ) -> Result<ProducerItem> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if portal_slot.is_set() {
            return Err(Error::QueryCancelled {
                reason: portal_slot.reason().message().to_owned(),
            });
        }
        if let Some(item) = guard.item.take() {
            return Ok(item);
        }
        if guard.closed {
            return Ok(ProducerItem::Done);
        }
        guard.demand = true;
        self.cvar.notify_all();
        loop {
            if portal_slot.is_set() {
                return Err(Error::QueryCancelled {
                    reason: portal_slot.reason().message().to_owned(),
                });
            }
            if let Some(item) = guard.item.take() {
                return Ok(item);
            }
            if guard.closed {
                return Ok(ProducerItem::Done);
            }
            if shutdown.load(Ordering::Acquire) {
                portal_slot.flag().store(true, Ordering::Release);
                guard.closed = true;
                self.cvar.notify_all();
                return Err(Error::QueryCancelled {
                    reason: "terminating connection due to server shutdown".to_owned(),
                });
            }
            if conn_cancel.load(Ordering::Acquire) {
                portal_slot.flag().store(true, Ordering::Release);
                guard.closed = true;
                self.cvar.notify_all();
                return Err(Error::QueryCancelled {
                    reason: "canceling statement due to user request".to_owned(),
                });
            }
            let wait_for = if let Some(dl) = deadline {
                let now = Instant::now();
                if now >= dl {
                    portal_slot.flag().store(true, Ordering::Release);
                    guard.closed = true;
                    self.cvar.notify_all();
                    return Err(Error::QueryCancelled {
                        reason: "canceling statement due to statement timeout".to_owned(),
                    });
                }
                (dl - now).min(Duration::from_millis(20))
            } else {
                Duration::from_millis(20)
            };
            let (next_guard, _) = self
                .cvar
                .wait_timeout(guard, wait_for)
                .unwrap_or_else(|e| e.into_inner());
            guard = next_guard;
        }
    }

    fn close(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.closed = true;
        guard.item = None;
        self.cvar.notify_all();
    }
}

/// Demand-driven streaming state for a suspended `PORTAL_ONE_SELECT` portal (`ADR-0112`).
pub(super) struct StreamingPortal {
    channel: Arc<PortalChannel>,
    portal_slot: crate::CancelSlot,
    join: Option<std::thread::JoinHandle<()>>,
    global_counter: Arc<AtomicUsize>,
    formats: Vec<i16>,
    current_batch: Option<ResultBatch>,
    batch_row_idx: usize,
    batch_mem: Option<MemoryReservation>,
    suspended_mem: Option<crate::SessionReservation>,
    finished: bool,
}

impl StreamingPortal {
    #[allow(clippy::too_many_arguments, clippy::disallowed_methods)] // bounded server portal worker
    pub(super) fn try_start(
        owned_ro: OwnedTxn,
        prepared: Arc<PreparedSql>,
        params: Vec<Value>,
        result_formats: &[i16],
        described: Option<&[DataType]>,
        query_pool: Option<Arc<QueryMemoryPool>>,
        search_path: Vec<String>,
        seq_state: Arc<Mutex<rizzdb_query::SessionSeqState>>,
        conn_cancel: &AtomicBool,
        pressure: Arc<crate::MemoryPressureController>,
        pid: u32,
        shutdown: &AtomicBool,
        deadline: Option<Instant>,
        disconnect_check: Option<rizzdb_query::DisconnectCheck>,
        global_counter: Arc<AtomicUsize>,
        max_global: usize,
    ) -> Result<Option<Self>> {
        if global_counter
            .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                (cur < max_global).then_some(cur + 1)
            })
            .is_err()
        {
            return Ok(None);
        }

        let channel = Arc::new(PortalChannel::new());
        let ch_hook = Arc::clone(&channel);
        let portal_slot = crate::CancelSlot::with_on_cancel(Arc::new(move || ch_hook.close()));
        let ch_bg = Arc::clone(&channel);
        let slot_bg = portal_slot.clone();
        let pool_bg = query_pool.clone();

        let builder = std::thread::Builder::new().name("rizzdb-portal".to_owned());
        #[cfg(debug_assertions)]
        let builder = builder.stack_size(8 * 1024 * 1024);

        let join = match builder.spawn(move || {
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let stmt = rizzdb_query::Statement::new()
                    .metered(pool_bg.as_ref())
                    .with_cancel_flag(Arc::clone(slot_bg.flag()))
                    .with_disconnect_check(disconnect_check)
                    .with_search_path(search_path)
                    .with_seq_state(seq_state)
                    .into_arc();
                let _active_query = pressure.enter_query(pid, slot_bg, Arc::clone(&stmt), 0);
                stmt.run(&owned_ro, || {
                    prepared.stream_query(&owned_ro, &params, |item| match item {
                        StreamItem::Columns(cols) => {
                            ch_bg.push_and_wait(ProducerItem::Columns(cols.to_vec()))
                        }
                        StreamItem::Batch(batch) => ch_bg.push_and_wait(ProducerItem::Batch(batch)),
                    })
                })
            }));
            match outcome {
                Ok(Ok(_)) => ch_bg.finish(ProducerItem::Done),
                Ok(Err(err)) => ch_bg.finish(ProducerItem::Err(err)),
                Err(_) => ch_bg.finish(ProducerItem::Err(Error::Io {
                    op: "portal_worker",
                    file: String::new(),
                    message: "streaming portal worker panicked".to_owned(),
                })),
            }
        }) {
            Ok(j) => j,
            Err(e) => {
                global_counter.fetch_sub(1, Ordering::AcqRel);
                return Err(crate::io_err("spawn_portal", e));
            }
        };

        let mut portal = Self {
            channel,
            portal_slot,
            join: Some(join),
            global_counter,
            formats: Vec::new(),
            current_batch: None,
            batch_row_idx: 0,
            batch_mem: None,
            suspended_mem: None,
            finished: false,
        };

        // Pull the initial `Columns` item immediately so result formats and described shape are
        // validated before emitting any `DataRow`.
        match portal
            .channel
            .pull_next(&portal.portal_slot, conn_cancel, shutdown, deadline)?
        {
            ProducerItem::Columns(cols) => {
                check_described_shape(described, &cols)?;
                portal.formats = resolve_result_formats(&cols, result_formats);
                Ok(Some(portal))
            }
            ProducerItem::Err(err) => Err(err),
            ProducerItem::Done => {
                portal.finished = true;
                Ok(Some(portal))
            }
            ProducerItem::Batch(batch) => {
                portal.current_batch = Some(batch);
                Ok(Some(portal))
            }
        }
    }

    /// Bytes currently retained in a suspended streaming portal batch.
    pub(super) fn suspended_bytes(&self) -> usize {
        self.suspended_mem
            .as_ref()
            .map_or(0, crate::SessionReservation::bytes)
    }

    /// Emits up to `max_rows` rows directly to `stream`. Returns `Ok(true)` if the portal ran to
    /// completion (`CommandComplete` written), or `Ok(false)` if suspended (`PortalSuspended`
    /// written).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn emit_rows(
        &mut self,
        stream: &mut ClientStream,
        max_rows: usize,
        query_pool: Option<&Arc<QueryMemoryPool>>,
        session_pool: &Arc<crate::SessionMemoryPool>,
        other_result_bytes: usize,
        other_conn_bytes: usize,
        conn_cancel: &Arc<AtomicBool>,
        shutdown: &AtomicBool,
        deadline: Option<Instant>,
        row_scratch: &mut Vec<u8>,
    ) -> Result<bool> {
        if self.portal_slot.is_set() {
            self.current_batch = None;
            self.batch_mem = None;
            self.suspended_mem = None;
            self.finished = true;
            return Err(Error::QueryCancelled {
                reason: self.portal_slot.reason().message().to_owned(),
            });
        }
        let mut guarded = CancelFlagGuard::new(stream, Arc::clone(conn_cancel), deadline);
        let stream: &mut ClientStream = &mut guarded;
        let mut emitted = 0usize;

        while emitted < max_rows {
            if self.portal_slot.is_set() {
                self.current_batch = None;
                self.batch_mem = None;
                self.suspended_mem = None;
                self.finished = true;
                return Err(Error::QueryCancelled {
                    reason: self.portal_slot.reason().message().to_owned(),
                });
            }
            if let Some(batch) = &self.current_batch {
                let remaining = batch.len().saturating_sub(self.batch_row_idx);
                if remaining > 0 {
                    let take = (max_rows - emitted).min(remaining);
                    for (i, row) in batch.rows().skip(self.batch_row_idx).take(take).enumerate() {
                        if self.portal_slot.is_set() {
                            self.current_batch = None;
                            self.batch_mem = None;
                            self.suspended_mem = None;
                            self.finished = true;
                            return Err(Error::QueryCancelled {
                                reason: self.portal_slot.reason().message().to_owned(),
                            });
                        }
                        check_frame_cancel_or_timeout(conn_cancel, deadline, emitted + i)?;
                        write_row_view(stream, row, &self.formats, row_scratch)
                            .map_err(|e| crate::io_err("pgwire_write", e))?;
                    }
                    self.batch_row_idx += take;
                    emitted += take;
                    if self.batch_row_idx >= batch.len() {
                        self.current_batch = None;
                        self.batch_row_idx = 0;
                        self.batch_mem = None;
                        self.suspended_mem = None;
                    }
                    if emitted == max_rows {
                        break;
                    }
                    continue;
                }
                self.current_batch = None;
                self.batch_row_idx = 0;
                self.batch_mem = None;
                self.suspended_mem = None;
            }

            if self.finished {
                break;
            }

            match self
                .channel
                .pull_next(&self.portal_slot, conn_cancel, shutdown, deadline)?
            {
                ProducerItem::Batch(batch) => {
                    if batch.is_empty() {
                        continue;
                    }
                    let bytes =
                        rizzdb_core::query_memory::columns_bytes(batch.columns(), batch.len());
                    let will_suspend_here = batch.len() > (max_rows - emitted);
                    if will_suspend_here {
                        let max_res = session_pool.max_portal_result_bytes_per_conn();
                        let total_res = other_result_bytes.saturating_add(bytes);
                        if total_res > max_res {
                            return Err(Error::MemoryBudgetExceeded {
                                used: total_res,
                                budget: max_res,
                            });
                        }
                        let total_conn = other_conn_bytes.saturating_add(bytes);
                        if total_conn > session_pool.per_conn_limit() {
                            return Err(Error::MemoryBudgetExceeded {
                                used: total_conn,
                                budget: session_pool.per_conn_limit(),
                            });
                        }
                        self.suspended_mem = Some(session_pool.reserve(bytes)?);
                        self.batch_mem = None;
                    } else {
                        self.suspended_mem = None;
                        self.batch_mem = match query_pool {
                            Some(pool) => Some(pool.reserve(bytes)?),
                            None => None,
                        };
                    }
                    self.current_batch = Some(batch);
                    self.batch_row_idx = 0;
                }
                ProducerItem::Done => {
                    self.finished = true;
                    break;
                }
                ProducerItem::Err(err) => {
                    self.finished = true;
                    return Err(err);
                }
                ProducerItem::Columns(_) => {}
            }
        }

        if self.finished && self.current_batch.is_none() {
            write_command_complete(stream, &format!("SELECT {emitted}"))
                .map_err(|e| crate::io_err("pgwire_write", e))?;
            Ok(true)
        } else {
            Ok(false)
        }
    }
}

impl Drop for StreamingPortal {
    fn drop(&mut self) {
        self.portal_slot.flag().store(true, Ordering::Release);
        self.channel.close();
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
        self.current_batch = None;
        self.batch_mem = None;
        self.suspended_mem = None;
        self.global_counter.fetch_sub(1, Ordering::AcqRel);
    }
}
