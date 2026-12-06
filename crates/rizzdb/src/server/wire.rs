//! PostgreSQL v3.0 wire transport (`Plain` TCP or `rustls` TLS) and message framing/codecs.

use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use rizzdb_core::{DataType, Error, Result, Value};
use rustls::{ServerConfig as RustlsServerConfig, ServerConnection, StreamOwned};

pub(super) const PG_PROTOCOL_V3: i32 = 196_608; // 3 << 16
pub(super) const PG_SSL_REQUEST: i32 = 80_877_103; // (1234 << 16) | 5679
pub(super) const PG_CANCEL_REQUEST: i32 = 80_877_102; // (1234 << 16) | 5678
pub(super) const MAX_MESSAGE_LEN: usize = 16 * 1024 * 1024; // 16 MiB cap per wire message

/// Client transport: plain TCP or `rustls`-encrypted TCP.
pub(super) enum ClientStream {
    Plain(TcpStream),
    Tls(Box<StreamOwned<ServerConnection, TcpStream>>),
}

impl ClientStream {
    pub(super) fn is_tls(&self) -> bool {
        matches!(self, Self::Tls(_))
    }

    pub(super) fn upgrade_tls(self, tls_cfg: Arc<RustlsServerConfig>) -> io::Result<Self> {
        match self {
            Self::Plain(tcp) => {
                let conn = ServerConnection::new(tls_cfg)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                // Complete the TLS handshake with a reasonable read timeout so a stalled peer
                // cannot block forever.
                let _ = tcp.set_read_timeout(Some(Duration::from_secs(10)));
                let mut tls = StreamOwned::new(conn, tcp);
                while tls.conn.is_handshaking() {
                    tls.conn.complete_io(&mut tls.sock)?;
                }
                let _ = tls.sock.set_read_timeout(Some(Duration::from_millis(100)));
                Ok(Self::Tls(Box::new(tls)))
            }
            Self::Tls(_) => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "connection is already using TLS",
            )),
        }
    }
}

impl Read for ClientStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.read(buf),
            Self::Tls(s) => s.read(buf),
        }
    }
}

impl Write for ClientStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.write(buf),
            Self::Tls(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Plain(s) => s.flush(),
            Self::Tls(s) => s.flush(),
        }
    }
}

/// Outcome of reading a startup packet on a newly accepted connection.
pub(super) enum StartupPacket {
    SslRequest,
    CancelRequest,
    Startup { params: Vec<(String, String)> },
    Closed,
}

/// Reads the next startup packet (with idle/shutdown awareness).
// Network socket deadline sits outside the deterministic engine core (ADR-0011).
#[allow(clippy::disallowed_methods)]
pub(super) fn read_startup_packet(
    stream: &mut ClientStream,
    shutdown: &AtomicBool,
    deadline: Option<Instant>,
) -> io::Result<StartupPacket> {
    let mut len_buf = [0u8; 4];
    loop {
        if shutdown.load(Ordering::Acquire) {
            return Ok(StartupPacket::Closed);
        }
        if let Some(d) = deadline
            && Instant::now() >= d
        {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "startup timeout"));
        }
        match stream.read_exact(&mut len_buf) {
            Ok(()) => break,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                continue;
            }
            Err(_) => return Ok(StartupPacket::Closed),
        }
    }
    let len = i32::from_be_bytes(len_buf);
    if len < 8 || (len as usize) > MAX_MESSAGE_LEN {
        return Ok(StartupPacket::Closed);
    }
    let mut rest = vec![0u8; (len as usize) - 4];
    read_exact_polling(stream, &mut rest, shutdown, deadline)?;
    let code = i32::from_be_bytes([rest[0], rest[1], rest[2], rest[3]]);
    if code == PG_SSL_REQUEST {
        return Ok(StartupPacket::SslRequest);
    }
    if code == PG_CANCEL_REQUEST {
        return Ok(StartupPacket::CancelRequest);
    }
    if code != PG_PROTOCOL_V3 {
        return Ok(StartupPacket::Closed);
    }
    let mut params = Vec::new();
    let mut i = 4;
    while i < rest.len() && rest[i] != 0 {
        let Some(k_end) = rest[i..].iter().position(|&b| b == 0) else {
            break;
        };
        let key = String::from_utf8_lossy(&rest[i..i + k_end]).into_owned();
        i += k_end + 1;
        let Some(v_end) = rest[i..].iter().position(|&b| b == 0) else {
            break;
        };
        let val = String::from_utf8_lossy(&rest[i..i + v_end]).into_owned();
        i += v_end + 1;
        params.push((key, val));
    }
    Ok(StartupPacket::Startup { params })
}

/// Reads `buf.len()` bytes while tolerating short read timeouts for shutdown polling.
// Network socket deadline sits outside the deterministic engine core (ADR-0011).
#[allow(clippy::disallowed_methods)]
pub(super) fn read_exact_polling(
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

/// Reads a single regular frontend message `(tag, body)`. Returns `Ok(None)` on a poll timeout
/// (so caller can enforce idle / idle-in-transaction timeouts and shutdown).
pub(super) fn try_read_message(
    stream: &mut ClientStream,
    shutdown: &AtomicBool,
) -> io::Result<Option<(u8, Vec<u8>)>> {
    let mut tag = [0u8; 1];
    match stream.read_exact(&mut tag) {
        Ok(()) => {}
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
    let mut len_buf = [0u8; 4];
    read_exact_polling(stream, &mut len_buf, shutdown, None)?;
    let len = i32::from_be_bytes(len_buf);
    if len < 4 || (len as usize) > MAX_MESSAGE_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid PostgreSQL message length {len}"),
        ));
    }
    let mut body = vec![0u8; (len as usize) - 4];
    read_exact_polling(stream, &mut body, shutdown, None)?;
    Ok(Some((tag[0], body)))
}

/// Reads a NUL-terminated UTF-8 string starting at `offset`, advancing `offset` past the NUL.
pub(super) fn read_cstr(buf: &[u8], offset: &mut usize) -> Result<String> {
    let start = *offset;
    let rel = buf
        .get(start..)
        .and_then(|s| s.iter().position(|&b| b == 0))
        .ok_or_else(|| Error::InvalidQuery {
            message: "unterminated wire string".to_owned(),
        })?;
    let s = String::from_utf8_lossy(&buf[start..start + rel]).into_owned();
    *offset = start + rel + 1;
    Ok(s)
}

pub(super) fn read_i16(buf: &[u8], offset: &mut usize) -> Result<i16> {
    let end = *offset + 2;
    let slice = buf.get(*offset..end).ok_or_else(|| Error::InvalidQuery {
        message: "truncated wire i16".to_owned(),
    })?;
    *offset = end;
    Ok(i16::from_be_bytes([slice[0], slice[1]]))
}

pub(super) fn read_i32(buf: &[u8], offset: &mut usize) -> Result<i32> {
    let end = *offset + 4;
    let slice = buf.get(*offset..end).ok_or_else(|| Error::InvalidQuery {
        message: "truncated wire i32".to_owned(),
    })?;
    *offset = end;
    Ok(i32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

/// Decodes a bound parameter from PostgreSQL text (`format == 0`) or binary (`format == 1`) wire
/// representation into a RizzDB [`Value`].
pub(super) fn decode_param(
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
    if let Some(res) = DataType::decode_pg_binary_oid(declared_oid, bytes) {
        return res;
    }
    match inferred_ty {
        Some(dt) => dt.decode_pg_binary(bytes),
        None => {
            let s = std::str::from_utf8(bytes).map_err(|e| Error::InvalidValue {
                message: format!("invalid UTF-8 binary param: {e}"),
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
    let text = std::str::from_utf8(bytes).map_err(|e| Error::InvalidValue {
        message: format!("invalid UTF-8 parameter: {e}"),
    })?;
    let target = inferred_ty.or_else(|| DataType::from_pg_oid(declared_oid));
    match target {
        Some(DataType::Bool) => match text.to_ascii_lowercase().as_str() {
            "t" | "true" | "1" | "on" | "y" | "yes" => Ok(Value::Bool(true)),
            "f" | "false" | "0" | "off" | "n" | "no" => Ok(Value::Bool(false)),
            _ => Err(Error::InvalidValue {
                message: format!("{text:?} is not a valid Bool"),
            }),
        },
        Some(dt) => dt.parse_value(text),
        None => Ok(Value::text(text)),
    }
}

/// Encodes a RizzDB [`Value`] into a PostgreSQL wire cell (`None` = SQL NULL) using either text
/// (`format == 0`) or binary (`format == 1`) representation.
pub(super) fn encode_value(val: &Value, format: i16) -> Option<Vec<u8>> {
    if format == 0 {
        val.pg_text().map(String::into_bytes)
    } else {
        val.pg_binary()
    }
}

/// Effective wire format code sent in `RowDescription` for column type `dt` given requested
/// format `req`.
pub(super) fn effective_result_format(dt: DataType, req: i16) -> i16 {
    if req == 1 && dt.pg_supports_binary() {
        1
    } else {
        0
    }
}

pub(super) fn write_msg(stream: &mut impl Write, tag: u8, payload: &[u8]) -> io::Result<()> {
    let len = i32::try_from(payload.len() + 4).expect("wire message fits in i32");
    stream.write_all(&[tag])?;
    stream.write_all(&len.to_be_bytes())?;
    stream.write_all(payload)
}

pub(super) fn write_auth_ok(stream: &mut impl Write) -> io::Result<()> {
    write_msg(stream, b'R', &0_i32.to_be_bytes())
}

pub(super) fn write_auth_cleartext(stream: &mut impl Write) -> io::Result<()> {
    write_msg(stream, b'R', &3_i32.to_be_bytes())
}

pub(super) fn write_param_status(
    stream: &mut impl Write,
    key: &str,
    value: &str,
) -> io::Result<()> {
    let mut buf = Vec::with_capacity(key.len() + value.len() + 2);
    buf.extend_from_slice(key.as_bytes());
    buf.push(0);
    buf.extend_from_slice(value.as_bytes());
    buf.push(0);
    write_msg(stream, b'S', &buf)
}

pub(super) fn write_backend_key(stream: &mut impl Write, pid: u32, secret: u32) -> io::Result<()> {
    let mut key_data = [0u8; 8];
    key_data[0..4].copy_from_slice(&pid.to_be_bytes());
    key_data[4..8].copy_from_slice(&secret.to_be_bytes());
    write_msg(stream, b'K', &key_data)
}

pub(super) fn write_ready(stream: &mut impl Write, status: u8) -> io::Result<()> {
    write_msg(stream, b'Z', &[status])
}

pub(super) fn write_empty_query(stream: &mut impl Write) -> io::Result<()> {
    write_msg(stream, b'I', &[])
}

pub(super) fn write_parse_complete(stream: &mut impl Write) -> io::Result<()> {
    write_msg(stream, b'1', &[])
}

pub(super) fn write_bind_complete(stream: &mut impl Write) -> io::Result<()> {
    write_msg(stream, b'2', &[])
}

pub(super) fn write_close_complete(stream: &mut impl Write) -> io::Result<()> {
    write_msg(stream, b'3', &[])
}

pub(super) fn write_no_data(stream: &mut impl Write) -> io::Result<()> {
    write_msg(stream, b'n', &[])
}

pub(super) fn write_portal_suspended(stream: &mut impl Write) -> io::Result<()> {
    write_msg(stream, b's', &[])
}

pub(super) fn write_command_complete(stream: &mut impl Write, tag: &str) -> io::Result<()> {
    let mut buf = Vec::with_capacity(tag.len() + 1);
    buf.extend_from_slice(tag.as_bytes());
    buf.push(0);
    write_msg(stream, b'C', &buf)
}

pub(super) fn write_error(stream: &mut impl Write, code: &str, message: &str) -> io::Result<()> {
    write_error_severity(stream, "ERROR", code, message)
}

pub(super) fn write_fatal(stream: &mut impl Write, code: &str, message: &str) -> io::Result<()> {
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
    buf.extend_from_slice(severity.as_bytes());
    buf.push(0);
    buf.push(b'V');
    buf.extend_from_slice(severity.as_bytes());
    buf.push(0);
    buf.push(b'C');
    buf.extend_from_slice(code.as_bytes());
    buf.push(0);
    buf.push(b'M');
    buf.extend_from_slice(message.as_bytes());
    buf.push(0);
    buf.push(0);
    write_msg(stream, b'E', &buf)
}

pub(super) fn write_param_description(stream: &mut impl Write, oids: &[i32]) -> io::Result<()> {
    let mut buf = Vec::with_capacity(2 + 4 * oids.len());
    let count = i16::try_from(oids.len()).expect("param count fits in i16");
    buf.extend_from_slice(&count.to_be_bytes());
    for &oid in oids {
        buf.extend_from_slice(&oid.to_be_bytes());
    }
    write_msg(stream, b't', &buf)
}

pub(super) fn write_row_description(
    stream: &mut impl Write,
    cols: &[(String, DataType)],
    formats: &[i16],
) -> io::Result<()> {
    let mut buf = Vec::new();
    let count = i16::try_from(cols.len()).expect("column count fits in i16");
    buf.extend_from_slice(&count.to_be_bytes());
    for (idx, (name, dt)) in cols.iter().enumerate() {
        let fmt = formats.get(idx).copied().unwrap_or(0);
        let type_size = dt.pg_type_size();
        buf.extend_from_slice(name.as_bytes());
        buf.push(0);
        buf.extend_from_slice(&0_i32.to_be_bytes()); // table OID
        buf.extend_from_slice(&0_i16.to_be_bytes()); // column attr number
        buf.extend_from_slice(&dt.pg_oid().to_be_bytes()); // type OID
        buf.extend_from_slice(&type_size.to_be_bytes()); // type size
        buf.extend_from_slice(&(-1_i32).to_be_bytes()); // type modifier
        buf.extend_from_slice(&fmt.to_be_bytes()); // format code (0 = text, 1 = binary)
    }
    write_msg(stream, b'T', &buf)
}

pub(super) fn write_data_row(
    stream: &mut impl Write,
    values: &[Value],
    formats: &[i16],
) -> io::Result<()> {
    let mut buf = Vec::new();
    let count = i16::try_from(values.len()).expect("column count fits in i16");
    buf.extend_from_slice(&count.to_be_bytes());
    for (idx, val) in values.iter().enumerate() {
        let fmt = formats.get(idx).copied().unwrap_or(0);
        match encode_value(val, fmt) {
            None => buf.extend_from_slice(&(-1_i32).to_be_bytes()),
            Some(bytes) => {
                let len = i32::try_from(bytes.len()).expect("cell fits in i32");
                buf.extend_from_slice(&len.to_be_bytes());
                buf.extend_from_slice(&bytes);
            }
        }
    }
    write_msg(stream, b'D', &buf)
}

pub(super) fn write_text_row(stream: &mut impl Write, cells: &[Option<&str>]) -> io::Result<()> {
    let mut buf = Vec::new();
    let count = i16::try_from(cells.len()).expect("column count fits in i16");
    buf.extend_from_slice(&count.to_be_bytes());
    for cell in cells {
        match cell {
            None => buf.extend_from_slice(&(-1_i32).to_be_bytes()),
            Some(text) => {
                let len = i32::try_from(text.len()).expect("cell fits in i32");
                buf.extend_from_slice(&len.to_be_bytes());
                buf.extend_from_slice(text.as_bytes());
            }
        }
    }
    write_msg(stream, b'D', &buf)
}

pub(super) fn sqlstate(err: &Error) -> &'static str {
    match err {
        Error::UnknownTableName { .. } => "42P01",
        Error::UnknownColumnName { .. } => "42703",
        Error::TableExists { .. } => "42P07",
        Error::InvalidQuery { .. } => "42601",
        Error::InvalidValue { .. } | Error::InvalidJson { .. } => "22P02",
        Error::NullViolation { .. } => "23502",
        Error::DuplicateKey { .. } | Error::UniqueViolation { .. } => "23505",
        Error::WriteConflict { .. } => "40001",
        Error::MemoryBudgetExceeded { .. } => "53200",
        Error::Unsupported { .. } => "0A000",
        _ => "XX000",
    }
}
