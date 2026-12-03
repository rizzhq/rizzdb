//! Zero-dependency PostgreSQL v3.0 wire protocol server (Phase 35).
//!
//! Speaks the PostgreSQL v3.0 Simple Query (`'Q'`) protocol over TCP with one owned
//! [`crate::Connection`] (`rizzdb_txn::Session`) per client connection. Disconnecting
//! mid-transaction drops the active transaction and releases its GC horizon pin immediately.

use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rizzdb_core::{DataType, Error, Result};
use rizzdb_query::SqlResult;
use rizzdb_txn::Engine;

use crate::{Connection, Database};

const PG_PROTOCOL_V3: i32 = 196_608; // 3 << 16
const PG_SSL_REQUEST: i32 = 80_877_103; // (1234 << 16) | 5679
const MAX_MESSAGE_LEN: usize = 16 * 1024 * 1024; // 16 MiB cap per wire message

/// Configuration for [`Server`].
#[derive(Clone, Debug)]
pub struct ServerConfig {
    /// Socket address to bind (e.g. `"127.0.0.1:5432"` or `"127.0.0.1:0"` for an ephemeral port).
    pub listen_addr: String,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            listen_addr: "127.0.0.1:5432".to_owned(),
        }
    }
}

/// A standalone PostgreSQL-wire server backed by a [`Database`].
pub struct Server;

impl Server {
    /// Binds a TCP listener and starts serving PostgreSQL v3.0 clients in the background.
    // Network I/O boundary (accept loop + per-client blocking TCP handlers) sits outside the
    // deterministic engine core (ADR-0011).
    #[allow(clippy::disallowed_methods)]
    pub fn start(db: Database, config: ServerConfig) -> Result<ServerHandle> {
        let listener = TcpListener::bind(&config.listen_addr).map_err(|e| io_err("tcp_bind", e))?;
        let local_addr = listener.local_addr().map_err(|e| io_err("tcp_addr", e))?;
        listener
            .set_nonblocking(true)
            .map_err(|e| io_err("tcp_nonblocking", e))?;

        let shutdown = Arc::new(AtomicBool::new(false));
        let next_pid = Arc::new(AtomicU32::new(1));
        let engine = db.engine_arc();
        let query_pool = db.query_memory_pool().cloned();

        let accept_shutdown = Arc::clone(&shutdown);
        let accept_thread = thread::Builder::new()
            .name("rizzdb-accept".to_owned())
            .spawn(move || {
                let mut clients: Vec<JoinHandle<()>> = Vec::new();
                while !accept_shutdown.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((stream, _peer)) => {
                            let pid = next_pid.fetch_add(1, Ordering::Relaxed);
                            let client_engine = Arc::clone(&engine);
                            let client_pool = query_pool.clone();
                            let client_shutdown = Arc::clone(&accept_shutdown);
                            if let Ok(h) = thread::Builder::new()
                                .name(format!("rizzdb-conn-{pid}"))
                                .spawn(move || {
                                    let _ = handle_client(
                                        stream,
                                        client_engine,
                                        client_pool,
                                        pid,
                                        &client_shutdown,
                                    );
                                })
                            {
                                clients.push(h);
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
            shutdown,
            accept_thread: Some(accept_thread),
        })
    }
}

/// Handle to a running [`Server`]. Call [`ServerHandle::shutdown`] for a clean, fallible close.
pub struct ServerHandle {
    db: Option<Database>,
    local_addr: SocketAddr,
    shutdown: Arc<AtomicBool>,
    accept_thread: Option<JoinHandle<()>>,
}

impl ServerHandle {
    /// The bound TCP address (useful when binding port `0`).
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Stops accepting new connections, joins all client threads (rolling back any uncommitted
    /// transactions and releasing their session pins), and closes the underlying [`Database`].
    pub fn shutdown(mut self) -> Result<()> {
        self.shutdown.store(true, Ordering::Release);
        if let Some(t) = self.accept_thread.take() {
            let _ = t.join();
        }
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
    }
}

fn io_err(op: &'static str, err: io::Error) -> Error {
    Error::Io {
        op,
        file: String::new(),
        message: err.to_string(),
    }
}

fn handle_client(
    mut stream: TcpStream,
    engine: Arc<Engine>,
    query_pool: Option<Arc<rizzdb_query::QueryMemoryPool>>,
    pid: u32,
    shutdown: &AtomicBool,
) -> io::Result<()> {
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));

    if !read_startup(&mut stream, shutdown)? {
        return Ok(());
    }

    // Send AuthenticationOk + ParameterStatus + BackendKeyData + ReadyForQuery('I').
    write_msg(&mut stream, b'R', &0_i32.to_be_bytes())?;
    write_param_status(&mut stream, "server_version", "15.0 (RizzDB)")?;
    write_param_status(&mut stream, "client_encoding", "UTF8")?;
    write_param_status(&mut stream, "standard_conforming_strings", "on")?;
    let mut key_data = [0u8; 8];
    key_data[0..4].copy_from_slice(&pid.to_be_bytes());
    key_data[4..8].copy_from_slice(&0x52_49_5A_5A_u32.to_be_bytes());
    write_msg(&mut stream, b'K', &key_data)?;
    write_ready(&mut stream, b'I')?;
    stream.flush()?;

    let mut conn = Connection {
        session: engine.session(),
        engine,
        query_pool,
        txn: None,
    };

    loop {
        if shutdown.load(Ordering::Acquire) {
            break;
        }
        let mut tag = [0u8; 1];
        match stream.read_exact(&mut tag) {
            Ok(()) => {}
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                continue;
            }
            Err(_) => break,
        }
        let mut len_buf = [0u8; 4];
        stream.read_exact(&mut len_buf)?;
        let len = i32::from_be_bytes(len_buf);
        if len < 4 || (len as usize) > MAX_MESSAGE_LEN {
            break;
        }
        let body_len = (len as usize) - 4;
        let mut body = vec![0u8; body_len];
        stream.read_exact(&mut body)?;

        match tag[0] {
            b'X' => break, // Terminate
            b'Q' => {
                // Simple Query: null-terminated UTF-8 SQL string.
                let sql = match body.iter().position(|&b| b == 0) {
                    Some(end) => String::from_utf8_lossy(&body[..end]).into_owned(),
                    None => String::from_utf8_lossy(&body).into_owned(),
                };
                handle_simple_query(&mut stream, &mut conn, &sql)?;
                let status = if conn.in_transaction() { b'T' } else { b'I' };
                write_ready(&mut stream, status)?;
                stream.flush()?;
            }
            other => {
                write_error(
                    &mut stream,
                    "0A000",
                    &format!("unsupported PostgreSQL wire message '{}'", other as char),
                )?;
                let status = if conn.in_transaction() { b'T' } else { b'I' };
                write_ready(&mut stream, status)?;
                stream.flush()?;
            }
        }
    }

    // Dropping `conn` automatically rolls back any uncommitted transaction and releases its pin.
    Ok(())
}

fn read_startup(stream: &mut TcpStream, shutdown: &AtomicBool) -> io::Result<bool> {
    loop {
        if shutdown.load(Ordering::Acquire) {
            return Ok(false);
        }
        let mut len_buf = [0u8; 4];
        match stream.read_exact(&mut len_buf) {
            Ok(()) => {}
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                continue;
            }
            Err(_) => return Ok(false),
        }
        let len = i32::from_be_bytes(len_buf);
        if len < 8 || (len as usize) > MAX_MESSAGE_LEN {
            return Ok(false);
        }
        let mut rest = vec![0u8; (len as usize) - 4];
        stream.read_exact(&mut rest)?;
        let code = i32::from_be_bytes([rest[0], rest[1], rest[2], rest[3]]);
        if code == PG_SSL_REQUEST {
            stream.write_all(b"N")?;
            stream.flush()?;
            continue;
        }
        return Ok(code == PG_PROTOCOL_V3);
    }
}

fn handle_simple_query(stream: &mut TcpStream, conn: &mut Connection, sql: &str) -> io::Result<()> {
    let stmts = split_statements(sql);
    if stmts.is_empty() {
        write_msg(stream, b'I', &[])?; // EmptyQueryResponse
        return Ok(());
    }
    for stmt in stmts {
        if let Err(err) = execute_one_statement(stream, conn, &stmt) {
            write_error(stream, sqlstate(&err), &err.to_string())?;
            break;
        }
    }
    Ok(())
}

fn execute_one_statement(stream: &mut TcpStream, conn: &mut Connection, stmt: &str) -> Result<()> {
    let trimmed = stmt.trim();
    let upper = trimmed.to_ascii_uppercase();
    let first_word = upper.split_whitespace().next().unwrap_or("");

    match first_word {
        "BEGIN" | "START" => {
            conn.begin()?;
            write_command_complete(stream, "BEGIN").map_err(|e| io_err("pgwire_write", e))?;
            return Ok(());
        }
        "COMMIT" => {
            conn.commit()?;
            write_command_complete(stream, "COMMIT").map_err(|e| io_err("pgwire_write", e))?;
            return Ok(());
        }
        "ROLLBACK" => {
            conn.rollback()?;
            write_command_complete(stream, "ROLLBACK").map_err(|e| io_err("pgwire_write", e))?;
            return Ok(());
        }
        "SET" => {
            write_command_complete(stream, "SET").map_err(|e| io_err("pgwire_write", e))?;
            return Ok(());
        }
        "SHOW" => {
            let what = trimmed
                .split_whitespace()
                .nth(1)
                .unwrap_or("server_version");
            let val = if what.eq_ignore_ascii_case("server_version") {
                "15.0 (RizzDB)"
            } else {
                ""
            };
            write_row_description(stream, &[(what.to_owned(), DataType::Text)])
                .map_err(|e| io_err("pgwire_write", e))?;
            write_data_row(stream, &[Some(val.to_owned())])
                .map_err(|e| io_err("pgwire_write", e))?;
            write_command_complete(stream, "SHOW").map_err(|e| io_err("pgwire_write", e))?;
            return Ok(());
        }
        _ => {}
    }

    match conn.execute(trimmed)? {
        SqlResult::Query(rs) => {
            write_row_description(stream, rs.columns()).map_err(|e| io_err("pgwire_write", e))?;
            let rows = rs.to_rows();
            let count = rows.len();
            for row in rows {
                let cells: Vec<Option<String>> =
                    row.iter().map(rizzdb_core::Value::pg_text).collect();
                write_data_row(stream, &cells).map_err(|e| io_err("pgwire_write", e))?;
            }
            write_command_complete(stream, &format!("SELECT {count}"))
                .map_err(|e| io_err("pgwire_write", e))?;
        }
        SqlResult::Explain(text) => {
            write_row_description(stream, &[("QUERY PLAN".to_owned(), DataType::Text)])
                .map_err(|e| io_err("pgwire_write", e))?;
            for line in text.lines() {
                write_data_row(stream, &[Some(line.to_owned())])
                    .map_err(|e| io_err("pgwire_write", e))?;
            }
            write_command_complete(stream, "EXPLAIN").map_err(|e| io_err("pgwire_write", e))?;
        }
        SqlResult::Affected(n) => {
            let tag = match first_word {
                "INSERT" => format!("INSERT 0 {n}"),
                "UPDATE" => format!("UPDATE {n}"),
                "DELETE" => format!("DELETE {n}"),
                _ => format!("OK {n}"),
            };
            write_command_complete(stream, &tag).map_err(|e| io_err("pgwire_write", e))?;
        }
        SqlResult::Ddl => {
            let tag = if upper.starts_with("CREATE TABLE") {
                "CREATE TABLE"
            } else if upper.starts_with("CREATE") {
                "CREATE INDEX"
            } else if upper.starts_with("DROP INDEX") {
                "DROP INDEX"
            } else {
                "OK"
            };
            write_command_complete(stream, tag).map_err(|e| io_err("pgwire_write", e))?;
        }
    }
    Ok(())
}

/// Splits a SQL string on top-level `;` (respecting `'...'` string literals and `--` comments).
fn split_statements(sql: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let bytes = sql.as_bytes();
    let mut i = 0;
    let mut in_str = false;

    while i < bytes.len() {
        let b = bytes[i];
        if in_str {
            let ch = sql[i..].chars().next().expect("valid utf8");
            cur.push(ch);
            i += ch.len_utf8();
            if b == b'\'' {
                if bytes.get(i) == Some(&b'\'') {
                    cur.push('\'');
                    i += 1;
                } else {
                    in_str = false;
                }
            }
            continue;
        }
        if b == b'-' && bytes.get(i + 1) == Some(&b'-') {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'\'' {
            in_str = true;
            cur.push('\'');
            i += 1;
        } else if b == b';' {
            let trimmed = cur.trim();
            if !trimmed.is_empty() {
                out.push(trimmed.to_owned());
            }
            cur.clear();
            i += 1;
        } else {
            let ch = sql[i..].chars().next().expect("valid utf8");
            cur.push(ch);
            i += ch.len_utf8();
        }
    }
    let trimmed = cur.trim();
    if !trimmed.is_empty() {
        out.push(trimmed.to_owned());
    }
    out
}

fn sqlstate(err: &Error) -> &'static str {
    match err {
        Error::UnknownTableName { .. } => "42P01",
        Error::UnknownColumnName { .. } => "42703",
        Error::InvalidQuery { .. } => "42601",
        Error::MemoryBudgetExceeded { .. } => "53200",
        Error::Unsupported { .. } => "0A000",
        Error::DuplicateKey { .. } | Error::UniqueViolation { .. } => "23505",
        _ => "XX000",
    }
}

fn write_msg(stream: &mut TcpStream, tag: u8, payload: &[u8]) -> io::Result<()> {
    let len = i32::try_from(payload.len() + 4).expect("wire message fits in i32");
    stream.write_all(&[tag])?;
    stream.write_all(&len.to_be_bytes())?;
    stream.write_all(payload)
}

fn write_param_status(stream: &mut TcpStream, key: &str, value: &str) -> io::Result<()> {
    let mut buf = Vec::with_capacity(key.len() + value.len() + 2);
    buf.extend_from_slice(key.as_bytes());
    buf.push(0);
    buf.extend_from_slice(value.as_bytes());
    buf.push(0);
    write_msg(stream, b'S', &buf)
}

fn write_ready(stream: &mut TcpStream, status: u8) -> io::Result<()> {
    write_msg(stream, b'Z', &[status])
}

fn write_command_complete(stream: &mut TcpStream, tag: &str) -> io::Result<()> {
    let mut buf = Vec::with_capacity(tag.len() + 1);
    buf.extend_from_slice(tag.as_bytes());
    buf.push(0);
    write_msg(stream, b'C', &buf)
}

fn write_error(stream: &mut TcpStream, code: &str, message: &str) -> io::Result<()> {
    let mut buf = Vec::new();
    buf.push(b'S');
    buf.extend_from_slice(b"ERROR\0");
    buf.push(b'C');
    buf.extend_from_slice(code.as_bytes());
    buf.push(0);
    buf.push(b'M');
    buf.extend_from_slice(message.as_bytes());
    buf.push(0);
    buf.push(0);
    write_msg(stream, b'E', &buf)
}

fn write_row_description(stream: &mut TcpStream, cols: &[(String, DataType)]) -> io::Result<()> {
    let mut buf = Vec::new();
    let count = i16::try_from(cols.len()).expect("column count fits in i16");
    buf.extend_from_slice(&count.to_be_bytes());
    for (name, dt) in cols {
        buf.extend_from_slice(name.as_bytes());
        buf.push(0);
        buf.extend_from_slice(&0_i32.to_be_bytes()); // table OID
        buf.extend_from_slice(&0_i16.to_be_bytes()); // column attr number
        buf.extend_from_slice(&dt.pg_oid().to_be_bytes()); // type OID
        buf.extend_from_slice(&(-1_i16).to_be_bytes()); // type size
        buf.extend_from_slice(&(-1_i32).to_be_bytes()); // type modifier
        buf.extend_from_slice(&0_i16.to_be_bytes()); // format code (0 = text)
    }
    write_msg(stream, b'T', &buf)
}

fn write_data_row(stream: &mut TcpStream, cells: &[Option<String>]) -> io::Result<()> {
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
