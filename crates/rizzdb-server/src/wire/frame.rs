//! PostgreSQL v3.0 startup, message-frame readers, parameter decoders, and backend writers.

use std::io::{self, Read, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::poll_io::{PollOutcome, WakeLatch};
use rizzdb_core::{DataType, Error};

use super::{
    ClientStream, MAX_STARTUP_MESSAGE_LEN, PG_CANCEL_REQUEST, PG_GSSENC_REQUEST, PG_PROTOCOL_V3,
    PG_SSL_REQUEST,
};

const READ_CHUNK_CAP: usize = 8 * 1024;

/// Outcome of reading a startup packet on a newly accepted connection.
pub(crate) enum StartupPacket {
    SslRequest,
    GssEncRequest,
    CancelRequest { pid: u32, secret_key: u32 },
    Startup { params: Vec<(String, String)> },
    InvalidEncoding(String),
    Closed,
}

/// Panic-free PostgreSQL v3.0 wire-decoding boundary (`ADR-0100`).
#[deny(
    clippy::indexing_slicing,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable,
    clippy::arithmetic_side_effects
)]
pub(crate) mod decode {
    use std::mem::size_of;

    use rizzdb_core::{DataType, Error, Result, Value};
    use zerocopy::byteorder::big_endian::{I16 as BeI16, I32 as BeI32, I64 as BeI64, U32 as BeU32};
    use zerocopy::{FromBytes, Immutable, KnownLayout, Unaligned};

    use super::{
        PG_CANCEL_REQUEST, PG_GSSENC_REQUEST, PG_PROTOCOL_V3, PG_SSL_REQUEST, StartupPacket,
    };

    /// Exact 12-byte PostgreSQL CancelRequest body (`code | pid | secret_key`).
    #[derive(Clone, Copy, Debug, FromBytes, KnownLayout, Immutable, Unaligned)]
    #[repr(C, packed)]
    struct PgCancelBodyWire {
        _code: BeI32,
        pid: BeU32,
        secret_key: BeU32,
    }
    const _: () = assert!(size_of::<PgCancelBodyWire>() == 12);

    /// Exact 16-byte PostgreSQL binary `interval` payload (`micros | days | months`).
    #[derive(Clone, Copy, Debug, FromBytes, KnownLayout, Immutable, Unaligned)]
    #[repr(C, packed)]
    struct PgBinaryIntervalWire {
        micros: BeI64,
        days: BeI32,
        months: BeI32,
    }
    const _: () = assert!(size_of::<PgBinaryIntervalWire>() == 16);

    /// Classifies fixed-format PostgreSQL pre-auth control frames (`SSLRequest`, `GSSENCRequest`,
    /// `CancelRequest`, truncated `<4B`, or unsupported protocol code). Returns `None` when `rest`
    /// begins with `PG_PROTOCOL_V3` and should proceed to parameter parsing.
    pub(crate) fn classify_startup_control(rest: &[u8]) -> Option<StartupPacket> {
        let Ok((code_raw, _)) = BeI32::ref_from_prefix(rest) else {
            return Some(StartupPacket::Closed);
        };
        let code = code_raw.get();
        if code == PG_SSL_REQUEST {
            return Some(StartupPacket::SslRequest);
        }
        if code == PG_GSSENC_REQUEST {
            return Some(StartupPacket::GssEncRequest);
        }
        if code == PG_CANCEL_REQUEST {
            return Some(match PgCancelBodyWire::ref_from_prefix(rest) {
                Ok((cancel, _)) => StartupPacket::CancelRequest {
                    pid: cancel.pid.get(),
                    secret_key: cancel.secret_key.get(),
                },
                Err(_) => StartupPacket::Closed,
            });
        }
        if code != PG_PROTOCOL_V3 {
            return Some(StartupPacket::Closed);
        }
        None
    }

    /// Parses the body (everything after the 4-byte length prefix) of a startup/SSL/GSS/Cancel
    /// packet. Shared between the non-blocking pre-auth reactor and blocking/TLS post-upgrade reads
    /// (`ADR-0110`).
    pub(crate) fn parse_startup_packet_body(rest: &[u8]) -> StartupPacket {
        if let Some(pkt) = classify_startup_control(rest) {
            return pkt;
        }
        let Ok((_, after_code)) = BeI32::ref_from_prefix(rest) else {
            return StartupPacket::Closed;
        };
        let mut params = Vec::new();
        let mut cursor = after_code;
        while let Some(&first) = cursor.first() {
            if first == 0 {
                break;
            }
            let Some(k_end) = cursor.iter().position(|&b| b == 0) else {
                break;
            };
            let Some((k_bytes, k_tail)) = cursor.split_at_checked(k_end) else {
                break;
            };
            let Ok(key) = std::str::from_utf8(k_bytes) else {
                return StartupPacket::InvalidEncoding(
                    "invalid byte sequence for encoding \"UTF8\" in startup parameter name"
                        .to_owned(),
                );
            };
            let Some((_, after_key_nul)) = k_tail.split_first() else {
                break;
            };
            let Some(v_end) = after_key_nul.iter().position(|&b| b == 0) else {
                break;
            };
            let Some((v_bytes, v_tail)) = after_key_nul.split_at_checked(v_end) else {
                break;
            };
            let Ok(val) = std::str::from_utf8(v_bytes) else {
                return StartupPacket::InvalidEncoding(
                    "invalid byte sequence for encoding \"UTF8\" in startup parameter value"
                        .to_owned(),
                );
            };
            let Some((_, next_cursor)) = v_tail.split_first() else {
                break;
            };
            params.push((key.to_owned(), val.to_owned()));
            cursor = next_cursor;
        }
        StartupPacket::Startup { params }
    }

    /// Reads a NUL-terminated UTF-8 string starting at `offset`, advancing `offset` past the NUL.
    /// Rejects invalid UTF-8 with [`Error::InvalidEncoding`] (SQLSTATE `22021`, `ADR-0100`).
    pub(crate) fn read_cstr(buf: &[u8], offset: &mut usize) -> Result<String> {
        let start = *offset;
        let tail = buf.get(start..).ok_or_else(|| Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: "unterminated wire string".to_owned(),
        })?;
        let rel = tail
            .iter()
            .position(|&b| b == 0)
            .ok_or_else(|| Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: "unterminated wire string".to_owned(),
            })?;
        let raw = tail.get(..rel).ok_or_else(|| Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: "unterminated wire string".to_owned(),
        })?;
        let s = std::str::from_utf8(raw)
            .map_err(|e| Error::InvalidEncoding {
                message: format!("invalid byte sequence for encoding \"UTF8\": {e}"),
            })?
            .to_owned();
        let next = start
            .checked_add(rel)
            .and_then(|n| n.checked_add(1))
            .ok_or_else(|| Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: "wire string offset overflow".to_owned(),
            })?;
        *offset = next;
        Ok(s)
    }

    /// Reads a big-endian `i16` starting at `offset` without panicking or allocating.
    pub(crate) fn read_i16_opt(buf: &[u8], offset: &mut usize) -> Option<i16> {
        let end = offset.checked_add(2)?;
        let slice = buf.get(*offset..end)?;
        let val = BeI16::ref_from_bytes(slice).ok()?;
        *offset = end;
        Some(val.get())
    }

    /// Reads a big-endian `i16` starting at `offset` without panicking.
    pub(crate) fn read_i16(buf: &[u8], offset: &mut usize) -> Result<i16> {
        read_i16_opt(buf, offset).ok_or_else(|| Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: "truncated wire i16".to_owned(),
        })
    }

    /// Reads a big-endian `i32` starting at `offset` without panicking or allocating.
    pub(crate) fn read_i32_opt(buf: &[u8], offset: &mut usize) -> Option<i32> {
        let end = offset.checked_add(4)?;
        let slice = buf.get(*offset..end)?;
        let val = BeI32::ref_from_bytes(slice).ok()?;
        *offset = end;
        Some(val.get())
    }

    /// Reads a big-endian `i32` starting at `offset` without panicking.
    pub(crate) fn read_i32(buf: &[u8], offset: &mut usize) -> Result<i32> {
        read_i32_opt(buf, offset).ok_or_else(|| Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: "truncated wire i32".to_owned(),
        })
    }

    /// Decodes a bound parameter from PostgreSQL text (`format == 0`) or binary (`format == 1`)
    /// wire representation into a RizzDB [`Value`], resolving text `TIMESTAMPTZ` values in `tz`
    /// (`ADR-0128`) and user-defined `ENUM` labels via `enums` (`ADR-0130`).
    pub(crate) fn decode_param(
        raw: Option<&[u8]>,
        format: i16,
        declared_oid: i32,
        inferred_ty: Option<DataType>,
        tz: &rizzdb_core::TimeZone,
        enums: rizzdb_core::ctx::EnumLookup<'_>,
    ) -> Result<Value> {
        let Some(bytes) = raw else {
            return Ok(Value::Null);
        };
        if format == 1 {
            return decode_binary_param(bytes, declared_oid, inferred_ty, enums);
        }
        if format != 0 {
            return Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: format!("unsupported parameter format code {format}"),
            });
        }
        decode_text_param(bytes, declared_oid, inferred_ty, tz, enums)
    }

    fn decode_binary_param(
        bytes: &[u8],
        declared_oid: i32,
        inferred_ty: Option<DataType>,
        enums: rizzdb_core::ctx::EnumLookup<'_>,
    ) -> Result<Value> {
        if declared_oid == 1186 {
            let iv =
                PgBinaryIntervalWire::ref_from_bytes(bytes).map_err(|_| Error::InvalidValue {
                    message: format!("invalid binary interval length {}", bytes.len()),
                })?;
            let micros = iv.micros.get();
            let days = iv.days.get();
            let months = iv.months.get();
            if months != 0 {
                return Err(Error::InvalidValue {
                    message: "month-based interval parameters are not supported".to_owned(),
                });
            }
            let secs = micros.wrapping_div(1_000_000);
            let rem_us = micros.wrapping_rem(1_000_000).unsigned_abs();
            let text = if rem_us == 0 {
                format!("{days} days {secs} seconds")
            } else {
                let sign = if micros < 0 && secs == 0 { "-" } else { "" };
                format!("{days} days {sign}{secs}.{rem_us:06} seconds")
            };
            return Ok(Value::text(&text));
        }
        if let Some(res) = DataType::decode_pg_binary_oid_with_enums(declared_oid, bytes, enums) {
            return res;
        }
        match inferred_ty {
            Some(dt) => dt.decode_pg_binary_with_enums(bytes, enums),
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
        tz: &rizzdb_core::TimeZone,
        enums: rizzdb_core::ctx::EnumLookup<'_>,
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
            Some(dt) => dt.parse_pg_text_param_with_enums(text, tz, enums),
            None if declared_oid == 16 => parse_bool(text),
            None => match DataType::decode_pg_text_oid_with_enums(declared_oid, text, tz, enums) {
                Some(res) => res,
                None => Ok(Value::text(text)),
            },
        }
    }
}

/// Snapshot of live user-defined `ENUM` catalog definitions captured from a transaction so
/// pgwire codecs and `COPY` stay consistent across streaming and suspended portals (`ADR-0130`).
///
/// Zero-allocating (`None`) when the snapshot contains no user-defined enums.
#[derive(Clone, Default)]
pub(crate) struct EnumSnapshot(
    Option<
        std::sync::Arc<
            rizzdb_core::FxMap<rizzdb_core::EnumTypeId, std::sync::Arc<rizzdb_core::EnumDef>>,
        >,
    >,
);

impl EnumSnapshot {
    pub(crate) fn from_txn(txn: &rizzdb_txn::Txn<'_>) -> Self {
        let live = txn.live_enums();
        if live.is_empty() {
            return Self(None);
        }
        let mut map = rizzdb_core::FxMap::with_capacity(live.len());
        for def in live {
            map.insert(def.id, def);
        }
        Self(Some(std::sync::Arc::new(map)))
    }

    pub(crate) fn from_txn_or_engine(
        txn: Option<&rizzdb_txn::Txn<'_>>,
        engine: &rizzdb_txn::Engine,
    ) -> Self {
        if let Some(tx) = txn {
            Self::from_txn(tx)
        } else {
            let ro = engine.begin_read_only();
            Self::from_txn(&ro)
        }
    }

    pub(crate) fn get(
        &self,
        id: rizzdb_core::EnumTypeId,
    ) -> Option<std::sync::Arc<rizzdb_core::EnumDef>> {
        self.0.as_ref().and_then(|m| m.get(&id).cloned())
    }
}

#[cfg(kani)]
pub(crate) use decode::{classify_startup_control, read_i16_opt, read_i32_opt};
pub(crate) use decode::{decode_param, parse_startup_packet_body, read_cstr, read_i16, read_i32};

/// Reads the next startup packet, waiting via `poll_readable` and capping pre-auth payload
/// allocation to [`MAX_STARTUP_MESSAGE_LEN`].
// Network socket deadline sits outside the deterministic engine core (ADR-0011).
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
    read_incremental_tracked_polling(stream, body_len, &mut rest, None, shutdown, deadline)?
        .map_err(|err| io::Error::new(io::ErrorKind::OutOfMemory, err.to_string()))?;
    Ok(parse_startup_packet_body(&rest))
}

/// Reads `buf.len()` bytes using event-driven `poll_readable` so reads wake immediately on data,
/// exact `deadline`, or shutdown without 100 ms busy-polling (`ADR-0110`).
// Network socket deadline sits outside the deterministic engine core (ADR-0011).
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
            && crate::clock::now() >= d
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
fn read_incremental_tracked_polling(
    stream: &mut ClientStream,
    total_len: usize,
    out: &mut rizzdb_core::TrackedBuf,
    mut slot: Option<&mut crate::SessionPoolSlot>,
    shutdown: &AtomicBool,
    deadline: Option<Instant>,
) -> io::Result<std::result::Result<(), Error>> {
    let release_before_drain =
        |out: &mut rizzdb_core::TrackedBuf, slot: &mut Option<&mut crate::SessionPoolSlot>| {
            *out = rizzdb_core::TrackedBuf::new_query(rizzdb_core::ctx::SharedResources::default());
            if let Some(s) = slot.as_deref_mut() {
                let _ = s.resize(0);
            }
        };
    let init = total_len.min(READ_CHUNK_CAP);
    if let Some(s) = slot.as_deref_mut()
        && let Err(err) = s.resize(init)
    {
        release_before_drain(out, &mut slot);
        drain_exact_polling(stream, total_len, shutdown, deadline)?;
        return Ok(Err(err));
    }
    if let Err(err) = out.try_reserve_exact(init) {
        release_before_drain(out, &mut slot);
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
            if let Some(s) = slot.as_deref_mut()
                && let Err(err) = s.resize(target)
            {
                release_before_drain(out, &mut slot);
                let remaining = total_len - read_so_far;
                if remaining > 0 {
                    drain_exact_polling(stream, remaining, shutdown, deadline)?;
                }
                return Ok(Err(err));
            }
            if let Err(err) = out.try_reserve_exact(target.saturating_sub(out.len())) {
                release_before_drain(out, &mut slot);
                let remaining = total_len - read_so_far;
                if remaining > 0 {
                    drain_exact_polling(stream, remaining, shutdown, deadline)?;
                }
                return Ok(Err(err));
            }
        }
        if let Err(err) = out.try_extend_from_slice(&chunk[..want]) {
            release_before_drain(out, &mut slot);
            let remaining = total_len - read_so_far;
            if remaining > 0 {
                drain_exact_polling(stream, remaining, shutdown, deadline)?;
            }
            return Ok(Err(err));
        }
    }
    Ok(Ok(()))
}

/// Threshold above which incoming wire frame bodies charge `SessionMemoryPool` and its backing
/// `QueryMemoryPool` (`ADR-0111`). Frames exceeding `session_pool.max_message_len()` are always
/// rejected upfront regardless of this threshold.
const METERED_FRAME_MIN_BYTES: usize = 64 * 1024;

/// A decoded wire message whose `body` is a [`rizzdb_core::TrackedBuf`] automatically charging its
/// live heap capacity to the server's [`crate::SessionMemoryPool`] and backing `QueryMemoryPool`
/// (`ADR-0111`, `ADR-0113`).
pub(crate) struct WireFrame {
    pub(crate) tag: u8,
    pub(crate) body: rizzdb_core::TrackedBuf,
    /// Mirrors `body`'s live bytes against [`crate::SessionMemoryPool::used`] while `body` itself
    /// reserves from `session_pool.backing()`.
    pub(crate) session_slot: Option<crate::SessionPoolSlot>,
    /// Populated when the frame's body exceeded the session/query budget and was drained into a
    /// fixed stack buffer without retaining heap memory.
    pub(crate) oom: Option<Error>,
}

/// Drains `total_len` bytes from `stream` into a fixed stack buffer without heap allocation so
/// wire framing remains synchronized after rejecting an oversized/OOM message (`ADR-0111`).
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
    let body_deadline = Some(crate::clock::now() + body_timeout);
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

/// Like [`try_read_message_poll`], but enforces the budget-scaled wire frame cap and reserves
/// frame bytes from `session_pool` (and its backing `QueryMemoryPool`) so concurrent large frames
/// cannot bypass the server memory budget (`ADR-0111`).
pub(crate) fn try_read_message_metered(
    stream: &mut ClientStream,
    shutdown: &AtomicBool,
    extra_wake: Option<&WakeLatch>,
    idle_deadline: Option<Instant>,
    max_len: usize,
    body_timeout: Duration,
    session_pool: Option<&Arc<crate::SessionMemoryPool>>,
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
    let body_deadline = Some(crate::clock::now() + body_timeout);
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

    let (body_res, mut session_slot) = if let Some(sp) = session_pool {
        if body_len > sp.max_message_len() {
            drain_exact_polling(stream, body_len, shutdown, body_deadline)?;
            return Ok(Some(WireFrame {
                tag: tag[0],
                body: empty_buf(),
                session_slot: None,
                oom: Some(Error::MemoryBudgetExceeded {
                    used: body_len,
                    budget: sp.max_message_len(),
                }),
            }));
        }
        if body_len >= METERED_FRAME_MIN_BYTES {
            // Fast-fail upfront before reading chunks if the advertised body cannot fit.
            if body_len > sp.remaining() {
                drain_exact_polling(stream, body_len, shutdown, body_deadline)?;
                return Ok(Some(WireFrame {
                    tag: tag[0],
                    body: empty_buf(),
                    session_slot: None,
                    oom: Some(Error::MemoryBudgetExceeded {
                        used: sp.used().saturating_add(body_len),
                        budget: sp.limit(),
                    }),
                }));
            }
            let backing = sp.backing();
            let res = backing.shared_resources();
            if let Some(rem) = res.get().remaining_bytes()
                && body_len > rem
            {
                drain_exact_polling(stream, body_len, shutdown, body_deadline)?;
                return Ok(Some(WireFrame {
                    tag: tag[0],
                    body: empty_buf(),
                    session_slot: None,
                    oom: Some(Error::MemoryBudgetExceeded {
                        used: backing.used().saturating_add(body_len),
                        budget: backing.limit(),
                    }),
                }));
            }
            let slot = match sp.reserve_slot(0) {
                Ok(s) => s,
                Err(err) => {
                    drain_exact_polling(stream, body_len, shutdown, body_deadline)?;
                    return Ok(Some(WireFrame {
                        tag: tag[0],
                        body: empty_buf(),
                        session_slot: None,
                        oom: Some(err),
                    }));
                }
            };
            (res, Some(slot))
        } else {
            (rizzdb_core::ctx::SharedResources::default(), None)
        }
    } else {
        (rizzdb_core::ctx::SharedResources::default(), None)
    };
    let mut body = rizzdb_core::TrackedBuf::new_query(body_res);
    if let Err(err) = read_incremental_tracked_polling(
        stream,
        body_len,
        &mut body,
        session_slot.as_mut(),
        shutdown,
        body_deadline,
    )? {
        drop(body);
        drop(session_slot);
        return Ok(Some(WireFrame {
            tag: tag[0],
            body: empty_buf(),
            session_slot: None,
            oom: Some(err),
        }));
    }
    Ok(Some(WireFrame {
        tag: tag[0],
        body,
        session_slot,
        oom: None,
    }))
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
    tz: &rizzdb_core::TimeZone,
    enums: rizzdb_core::ctx::EnumLookup<'_>,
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
            row.column_type(idx)
                .write_pg_text_value_with_enums(&val, tz, enums, scratch)
        } else {
            row.column_type(idx)
                .write_pg_binary_value_with_enums(&val, enums, scratch)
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

#[cfg(test)]
mod decode_tests {
    use super::{decode_param, parse_startup_packet_body, read_cstr, read_i16, read_i32};

    #[test]
    fn pgwire_decode_boundary_survives_random_buffers() {
        let mut state: u64 = 0x8282_0004_9E37_79B9;
        let mut next_u64 = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let mut buf = [0u8; 64];
        for iter in 0..20_000u32 {
            let len = (next_u64() as usize) % buf.len();
            let slice = &mut buf[..len];
            for b in slice.iter_mut() {
                *b = next_u64() as u8;
            }
            let _ = parse_startup_packet_body(slice);
            let mut off = 0usize;
            let _ = read_cstr(slice, &mut off);
            let mut off16 = (next_u64() as usize) % (len + 4);
            let _ = read_i16(slice, &mut off16);
            let mut off32 = (next_u64() as usize) % (len + 4);
            let _ = read_i32(slice, &mut off32);
            let fmt = if iter % 2 == 0 { 1 } else { 0 };
            let oid = match iter % 4 {
                0 => 1186,
                1 => 23,
                2 => 16,
                _ => 25,
            };
            let _ = decode_param(
                Some(slice),
                fmt,
                oid,
                None,
                &rizzdb_core::TimeZone::UTC,
                &|_| None,
            );
        }
    }
}
