//! PostgreSQL v3.0 connection session state machine: TLS upgrade, authentication, Simple Query,
//! Extended Query (`Parse`/`Bind`/`Describe`/`Execute`/`Close`/`Flush`/`Sync`), transaction error
//! recovery, idle/idle-in-transaction timeouts, and server control commands (`BACKUP`, `SHOW`, ...).

use std::collections::HashMap;
use std::io::{self, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use rizzdb_core::result::ResultSet;
use rizzdb_core::{CatalogVersion, DataType, Error, Result, Value};
use rizzdb_log::{StdVfs, Vfs};
use rizzdb_query::{PreparedDescription, PreparedSql, SqlResult};
use rizzdb_txn::{BackupOptions, Engine};

use crate::Connection;

use super::wire::{
    ClientStream, StartupPacket, decode_param, effective_result_format, read_cstr, read_i16,
    read_i32, read_startup_packet, sqlstate, try_read_message, write_auth_cleartext, write_auth_ok,
    write_backend_key, write_bind_complete, write_close_complete, write_command_complete,
    write_empty_query, write_error, write_fatal, write_no_data, write_param_description,
    write_param_status, write_parse_complete, write_portal_suspended, write_ready,
    write_row_description, write_row_view,
};
use super::{AuthConfig, ServerRuntime};

const MAX_STATEMENTS_PER_CONN: usize = 256;
const MAX_PORTALS_PER_CONN: usize = 64;

#[derive(Clone, Debug)]
enum ControlCommand {
    Begin,
    Commit,
    Rollback,
    Set,
    Show(String),
    Deallocate(Option<String>),
    DiscardAll,
    Backup(String),
}

enum StatementKind {
    Empty,
    Control(ControlCommand),
    Sql {
        prepared: Arc<PreparedSql>,
        declared_param_oids: Vec<i32>,
        /// Cached `(catalog_version, param_types, desc)` to avoid re-binding on every Bind/Describe.
        cached_desc: Option<(CatalogVersion, Vec<Option<DataType>>, StatementDesc)>,
    },
}

struct StoredStatement {
    kind: StatementKind,
}

type StatementDesc = (Vec<i32>, Option<Vec<(String, DataType)>>);

enum PortalResult {
    Rows {
        rs: ResultSet,
        formats: Vec<i16>,
        cursor: usize,
        tag: String,
    },
    Command(String),
    Empty,
}

struct StoredPortal {
    stmt_name: String,
    params: Vec<Value>,
    result_formats: Vec<i16>,
    /// Populated lazily on first `Execute` (or resumed across `PortalSuspended` batches).
    executed: Option<PortalResult>,
}

struct SessionState {
    conn: Connection,
    statements: HashMap<String, StoredStatement>,
    portals: HashMap<String, StoredPortal>,
    /// Reusable per-row wire encoding buffer.
    row_scratch: Vec<u8>,
    /// Inside an Extended Query pipeline: ignore messages until `Sync` after an error.
    skip_until_sync: bool,
    /// Inside a `BEGIN` block where a statement failed: reject everything until `ROLLBACK`/`COMMIT`.
    txn_aborted: bool,
    /// Per-connection cancellation flag set by PostgreSQL `CancelRequest`.
    cancel_flag: Arc<AtomicBool>,
    /// Server shutdown flag.
    shutdown: Arc<AtomicBool>,
    /// Cooperative per-statement timeout.
    statement_timeout: Option<Duration>,
    /// Cloned non-blocking TCP handle for peer-disconnect detection during long queries.
    disconnect_tcp: Option<TcpStream>,
}

impl SessionState {
    fn current_catalog_version(&self) -> CatalogVersion {
        if let Some(tx) = self.conn.txn.as_ref() {
            tx.snapshot().catalog_version
        } else {
            self.conn.engine.catalog_version()
        }
    }

    fn ready_status(&self) -> u8 {
        if self.txn_aborted {
            b'E'
        } else if self.conn.in_transaction() {
            b'T'
        } else {
            b'I'
        }
    }

    fn mark_error(&mut self) {
        if self.conn.in_transaction() {
            // Roll back immediately so the MVCC snapshot pin is released right away, while
            // keeping `txn_aborted = true` until the client issues ROLLBACK/COMMIT.
            let _ = self.conn.rollback();
            self.txn_aborted = true;
        }
    }
}

// Network connection timeouts sit outside the deterministic engine core (ADR-0011).
#[allow(clippy::disallowed_methods)]
pub(super) fn handle_client(
    tcp: TcpStream,
    runtime: Arc<ServerRuntime>,
    pid: u32,
) -> io::Result<()> {
    let _ = tcp.set_nodelay(true);
    let _ = tcp.set_read_timeout(Some(Duration::from_millis(100)));

    let mut stream = ClientStream::plain(tcp);
    let startup_deadline = runtime.connection_timeout.map(|t| Instant::now() + t);

    // 1. Startup & optional TLS upgrade.
    let startup_params = loop {
        match read_startup_packet(&mut stream, &runtime.shutdown, startup_deadline) {
            Ok(StartupPacket::SslRequest) => {
                #[cfg(feature = "tls")]
                if let Some(tls_cfg) = &runtime.tls_config {
                    stream.write_all(b"S")?;
                    stream.flush()?;
                    stream = stream.upgrade_tls(Arc::clone(tls_cfg))?;
                } else {
                    stream.write_all(b"N")?;
                    stream.flush()?;
                }
                #[cfg(not(feature = "tls"))]
                {
                    stream.write_all(b"N")?;
                    stream.flush()?;
                }
            }
            Ok(StartupPacket::CancelRequest {
                pid: target_pid,
                secret_key: target_key,
            }) => {
                if let Ok(map) = runtime.active_cancels.lock()
                    && let Some(flag) = map.get(&(target_pid, target_key))
                {
                    flag.store(true, Ordering::Release);
                }
                return Ok(());
            }
            Ok(StartupPacket::Closed) => return Ok(()),
            Ok(StartupPacket::Startup { params }) => break params,
            Err(e) if e.kind() == io::ErrorKind::TimedOut => {
                runtime
                    .metrics
                    .connection_timeouts
                    .fetch_add(1, Ordering::Relaxed);
                return Ok(());
            }
            Err(_) => return Ok(()),
        }
    };

    // Enforce require_tls if configured.
    if runtime.require_tls && !stream.is_tls() {
        runtime
            .metrics
            .auth_failures
            .fetch_add(1, Ordering::Relaxed);
        let _ = write_fatal(&mut stream, "28000", "TLS connection is required");
        let _ = stream.flush();
        return Ok(());
    }

    // 2. Authentication.
    if let Some(auth) = &runtime.auth
        && !authenticate(
            &mut stream,
            auth,
            &startup_params,
            &runtime.shutdown,
            startup_deadline,
        )?
    {
        runtime
            .metrics
            .auth_failures
            .fetch_add(1, Ordering::Relaxed);
        return Ok(());
    }

    // 3. Startup completion.
    let secret_key = 0x52_49_5A_5A_u32 ^ pid.wrapping_mul(0x9E37_79B9);
    let cancel_flag = Arc::new(AtomicBool::new(false));
    if let Ok(mut map) = runtime.active_cancels.lock() {
        map.insert((pid, secret_key), Arc::clone(&cancel_flag));
    }
    struct CancelRegGuard {
        runtime: Arc<ServerRuntime>,
        key: (u32, u32),
    }
    impl Drop for CancelRegGuard {
        fn drop(&mut self) {
            if let Ok(mut map) = self.runtime.active_cancels.lock() {
                map.remove(&self.key);
            }
        }
    }
    let _cancel_guard = CancelRegGuard {
        runtime: Arc::clone(&runtime),
        key: (pid, secret_key),
    };

    write_auth_ok(&mut stream)?;
    write_param_status(&mut stream, "server_version", "15.0 (RizzDB)")?;
    write_param_status(&mut stream, "server_encoding", "UTF8")?;
    write_param_status(&mut stream, "client_encoding", "UTF8")?;
    write_param_status(&mut stream, "standard_conforming_strings", "on")?;
    write_param_status(&mut stream, "DateStyle", "ISO, MDY")?;
    write_param_status(&mut stream, "integer_datetimes", "on")?;
    write_param_status(&mut stream, "TimeZone", "UTC")?;
    write_backend_key(&mut stream, pid, secret_key)?;
    write_ready(&mut stream, b'I')?;
    stream.flush()?;

    let disconnect_tcp = stream.try_clone_tcp();
    let mut state = SessionState {
        conn: Connection {
            session: runtime.engine.session(),
            engine: Arc::clone(&runtime.engine),
            query_pool: runtime.query_pool.clone(),
            statement_timeout: runtime.statement_timeout,
            txn: None,
        },
        statements: HashMap::new(),
        portals: HashMap::new(),
        row_scratch: Vec::with_capacity(256),
        skip_until_sync: false,
        txn_aborted: false,
        cancel_flag,
        shutdown: Arc::clone(&runtime.shutdown),
        statement_timeout: runtime.statement_timeout,
        disconnect_tcp,
    };

    let mut last_activity = Instant::now();

    loop {
        if runtime.shutdown.load(Ordering::Acquire) {
            break;
        }
        let msg = match try_read_message(&mut stream, &runtime.shutdown) {
            Ok(Some(m)) => {
                last_activity = Instant::now();
                m
            }
            Ok(None) => {
                let idle = last_activity.elapsed();
                if let Some(txn_timeout) = runtime.idle_in_transaction_timeout
                    && (state.conn.in_transaction() || state.txn_aborted)
                    && idle >= txn_timeout
                {
                    let _ = state.conn.rollback();
                    state.txn_aborted = false;
                    runtime
                        .metrics
                        .idle_txn_timeouts
                        .fetch_add(1, Ordering::Relaxed);
                    let _ = write_fatal(
                        &mut stream,
                        "25P03",
                        "terminating connection due to idle-in-transaction timeout",
                    );
                    let _ = stream.flush();
                    break;
                }
                if let Some(conn_timeout) = runtime.connection_timeout
                    && idle >= conn_timeout
                {
                    let _ = state.conn.rollback();
                    runtime
                        .metrics
                        .connection_timeouts
                        .fetch_add(1, Ordering::Relaxed);
                    let _ = write_fatal(
                        &mut stream,
                        "57P01",
                        "terminating connection due to idle connection timeout",
                    );
                    let _ = stream.flush();
                    break;
                }
                continue;
            }
            Err(_) => break,
        };

        let (tag, body) = msg;
        if tag == b'X' {
            break;
        }

        // In Extended Query, after an error we discard messages until `Sync` ('S').
        if state.skip_until_sync {
            if tag == b'S' {
                state.skip_until_sync = false;
                write_ready(&mut stream, state.ready_status())?;
                stream.flush()?;
            }
            continue;
        }

        // Clear any stale cancel flag from a previous statement before dispatching the next one.
        state.cancel_flag.store(false, Ordering::Release);

        let panicked = match tag {
            b'Q' => {
                let sql = match body.iter().position(|&b| b == 0) {
                    Some(end) => String::from_utf8_lossy(&body[..end]).into_owned(),
                    None => String::from_utf8_lossy(&body).into_owned(),
                };
                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    handle_simple_query(&mut stream, &mut state, &runtime, &sql)
                })) {
                    Ok(res) => {
                        res?;
                        write_ready(&mut stream, state.ready_status())?;
                        stream.flush()?;
                        false
                    }
                    Err(_) => true,
                }
            }
            b'P' => match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                handle_parse(&mut state, &body)
            })) {
                Ok(Ok(())) => {
                    write_parse_complete(&mut stream)?;
                    false
                }
                Ok(Err(err)) => {
                    state.mark_error();
                    state.skip_until_sync = true;
                    write_error(&mut stream, sqlstate(&err), &err.to_string())?;
                    false
                }
                Err(_) => true,
            },
            b'B' => match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                handle_bind(&mut state, &body)
            })) {
                Ok(Ok(())) => {
                    write_bind_complete(&mut stream)?;
                    false
                }
                Ok(Err(err)) => {
                    state.mark_error();
                    state.skip_until_sync = true;
                    write_error(&mut stream, sqlstate(&err), &err.to_string())?;
                    false
                }
                Err(_) => true,
            },
            b'D' => match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                handle_describe(&mut stream, &mut state, &body)
            })) {
                Ok(Ok(())) => false,
                Ok(Err(err)) => {
                    state.mark_error();
                    state.skip_until_sync = true;
                    write_error(&mut stream, sqlstate(&err), &err.to_string())?;
                    false
                }
                Err(_) => true,
            },
            b'E' => match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                handle_execute(&mut stream, &mut state, &runtime, &body)
            })) {
                Ok(Ok(())) => false,
                Ok(Err(err)) => {
                    let code = aborted_sqlstate(&state, &err);
                    state.mark_error();
                    state.skip_until_sync = true;
                    write_error(&mut stream, code, &err.to_string())?;
                    false
                }
                Err(_) => true,
            },
            b'C' => match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                handle_close(&mut state, &body)
            })) {
                Ok(Ok(())) => {
                    write_close_complete(&mut stream)?;
                    false
                }
                Ok(Err(err)) => {
                    state.mark_error();
                    state.skip_until_sync = true;
                    write_error(&mut stream, sqlstate(&err), &err.to_string())?;
                    false
                }
                Err(_) => true,
            },
            b'H' => {
                stream.flush()?;
                false
            }
            b'S' => {
                write_ready(&mut stream, state.ready_status())?;
                stream.flush()?;
                false
            }
            other => {
                write_error(
                    &mut stream,
                    "0A000",
                    &format!("unsupported PostgreSQL wire message '{}'", other as char),
                )?;
                write_ready(&mut stream, state.ready_status())?;
                stream.flush()?;
                false
            }
        };
        if panicked {
            state.mark_error();
            write_error(
                &mut stream,
                "XX000",
                "internal error during statement execution",
            )?;
            if tag == b'Q' {
                write_ready(&mut stream, state.ready_status())?;
                stream.flush()?;
            } else {
                state.skip_until_sync = true;
            }
        }
    }

    // Dropping `state` drops `Connection`, rolling back any active txn and releasing its pin.
    Ok(())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = a.len() ^ b.len();
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= usize::from(x ^ y);
    }
    diff == 0
}

// Network auth deadline sits outside the deterministic engine core (ADR-0011).
#[allow(clippy::disallowed_methods)]
fn authenticate(
    stream: &mut ClientStream,
    auth: &AuthConfig,
    startup_params: &[(String, String)],
    shutdown: &AtomicBool,
    deadline: Option<Instant>,
) -> io::Result<bool> {
    let client_user = startup_params
        .iter()
        .find(|(k, _)| k == "user")
        .map(|(_, v)| v.as_str())
        .unwrap_or("");
    write_auth_cleartext(stream)?;
    stream.flush()?;

    // Wait for PasswordMessage ('p').
    loop {
        if shutdown.load(Ordering::Acquire) {
            return Ok(false);
        }
        if let Some(d) = deadline
            && Instant::now() >= d
        {
            return Ok(false);
        }
        match try_read_message(stream, shutdown)? {
            None => continue,
            Some((b'p', body)) => {
                let end = body.iter().position(|&b| b == 0).unwrap_or(body.len());
                let pw = &body[..end];
                let user_ok = auth
                    .user
                    .as_deref()
                    .is_none_or(|expected| expected == client_user);
                let pw_ok = constant_time_eq(pw, auth.password.as_bytes());
                if user_ok && pw_ok {
                    return Ok(true);
                }
                write_fatal(
                    stream,
                    "28P01",
                    &format!("password authentication failed for user \"{client_user}\""),
                )?;
                stream.flush()?;
                return Ok(false);
            }
            Some(_) => {
                write_fatal(stream, "08P01", "expected password message")?;
                stream.flush()?;
                return Ok(false);
            }
        }
    }
}

fn parse_control_command(stmt: &str) -> Result<Option<ControlCommand>> {
    let trimmed = stmt.trim().trim_end_matches(';').trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let upper = trimmed.to_ascii_uppercase();
    let mut words = upper.split_whitespace();
    let first = words.next().unwrap_or("");
    match first {
        "BEGIN" | "START" => Ok(Some(ControlCommand::Begin)),
        "COMMIT" | "END" => Ok(Some(ControlCommand::Commit)),
        "ROLLBACK" | "ABORT" => Ok(Some(ControlCommand::Rollback)),
        "SET" => Ok(Some(ControlCommand::Set)),
        "SHOW" => {
            let what = trimmed
                .split_whitespace()
                .nth(1)
                .unwrap_or("server_version")
                .trim_end_matches(';');
            Ok(Some(ControlCommand::Show(what.to_owned())))
        }
        "DEALLOCATE" => {
            let rest = trimmed
                .split_whitespace()
                .nth(1)
                .map(|w| {
                    if w.eq_ignore_ascii_case("PREPARE") {
                        trimmed.split_whitespace().nth(2).unwrap_or("ALL")
                    } else {
                        w
                    }
                })
                .unwrap_or("ALL");
            if rest.eq_ignore_ascii_case("ALL") {
                Ok(Some(ControlCommand::Deallocate(None)))
            } else {
                Ok(Some(ControlCommand::Deallocate(Some(
                    rest.trim_matches('"').to_owned(),
                ))))
            }
        }
        "DISCARD" => Ok(Some(ControlCommand::DiscardAll)),
        "BACKUP" => {
            let dest = parse_backup_dest(trimmed)?;
            Ok(Some(ControlCommand::Backup(dest)))
        }
        _ => Ok(None),
    }
}

/// Parses `BACKUP [DATABASE] TO '<path>'`.
fn parse_backup_dest(stmt: &str) -> Result<String> {
    let upper = stmt.to_ascii_uppercase();
    let rest = upper
        .strip_prefix("BACKUP")
        .ok_or_else(|| Error::InvalidQuery {
            message: "expected BACKUP".to_owned(),
        })?;
    let trimmed_offset = stmt.len() - rest.trim_start().len();
    let mut tail = &stmt[trimmed_offset..];
    if tail
        .get(..8)
        .is_some_and(|w| w.eq_ignore_ascii_case("DATABASE"))
        && tail
            .as_bytes()
            .get(8)
            .is_some_and(|b| b.is_ascii_whitespace())
    {
        tail = tail[8..].trim_start();
    }
    if !(tail.get(..2).is_some_and(|w| w.eq_ignore_ascii_case("TO"))
        && tail
            .as_bytes()
            .get(2)
            .is_some_and(|b| b.is_ascii_whitespace()))
    {
        return Err(Error::InvalidQuery {
            message: "syntax: BACKUP [DATABASE] TO '<directory>'".to_owned(),
        });
    }
    let path_tok = tail[2..].trim();
    if path_tok.len() >= 2 && path_tok.starts_with('\'') && path_tok.ends_with('\'') {
        let inner = path_tok[1..path_tok.len() - 1].replace("''", "'");
        if inner.is_empty() {
            return Err(Error::InvalidQuery {
                message: "BACKUP destination path cannot be empty".to_owned(),
            });
        }
        Ok(inner)
    } else {
        Err(Error::InvalidQuery {
            message: "BACKUP destination must be a single-quoted path literal".to_owned(),
        })
    }
}

fn check_not_aborted(state: &SessionState, is_rollback_or_commit: bool) -> Result<()> {
    if state.txn_aborted && !is_rollback_or_commit {
        return Err(Error::InvalidQuery {
            message:
                "current transaction is aborted, commands ignored until end of transaction block"
                    .to_owned(),
        });
    }
    Ok(())
}

fn aborted_sqlstate(state: &SessionState, err: &Error) -> &'static str {
    if state.txn_aborted && err.to_string().contains("current transaction is aborted") {
        "25P02"
    } else {
        sqlstate(err)
    }
}

fn handle_simple_query(
    stream: &mut ClientStream,
    state: &mut SessionState,
    runtime: &ServerRuntime,
    sql: &str,
) -> io::Result<()> {
    let stmts = split_statements(sql);
    if stmts.is_empty() {
        write_empty_query(stream)?;
        return Ok(());
    }
    for stmt in stmts {
        runtime
            .metrics
            .queries_total
            .fetch_add(1, Ordering::Relaxed);
        if let Err(err) = execute_simple_statement(stream, state, &runtime.engine, &stmt) {
            let code = aborted_sqlstate(state, &err);
            state.mark_error();
            write_error(stream, code, &err.to_string())?;
            break;
        }
    }
    Ok(())
}

fn execute_control(
    state: &mut SessionState,
    engine: &Arc<Engine>,
    cmd: &ControlCommand,
    result_formats: &[i16],
) -> Result<PortalResult> {
    let is_end = matches!(cmd, ControlCommand::Commit | ControlCommand::Rollback);
    check_not_aborted(state, is_end)?;

    match cmd {
        ControlCommand::Begin => {
            state.conn.begin()?;
            Ok(PortalResult::Command("BEGIN".to_owned()))
        }
        ControlCommand::Commit => {
            if state.txn_aborted {
                state.txn_aborted = false;
                return Ok(PortalResult::Command("ROLLBACK".to_owned()));
            }
            if state.conn.in_transaction() {
                state.conn.commit()?;
            }
            Ok(PortalResult::Command("COMMIT".to_owned()))
        }
        ControlCommand::Rollback => {
            if state.txn_aborted {
                state.txn_aborted = false;
                return Ok(PortalResult::Command("ROLLBACK".to_owned()));
            }
            if state.conn.in_transaction() {
                state.conn.rollback()?;
            }
            Ok(PortalResult::Command("ROLLBACK".to_owned()))
        }
        ControlCommand::Set => Ok(PortalResult::Command("SET".to_owned())),
        ControlCommand::Show(what) => {
            let val = show_value(what);
            let cols = vec![(what.clone(), DataType::Text)];
            let fmts = resolve_result_formats(&cols, result_formats);
            let rs = ResultSet::from_rows(cols, vec![vec![Value::text(val)]]);
            Ok(PortalResult::Rows {
                rs,
                formats: fmts,
                cursor: 0,
                tag: "SHOW".to_owned(),
            })
        }
        ControlCommand::Deallocate(name) => {
            match name {
                None => state.statements.clear(),
                Some(n) => {
                    state.statements.remove(n);
                }
            }
            Ok(PortalResult::Command("DEALLOCATE".to_owned()))
        }
        ControlCommand::DiscardAll => {
            state.statements.clear();
            state.portals.clear();
            Ok(PortalResult::Command("DISCARD ALL".to_owned()))
        }
        ControlCommand::Backup(dest) => {
            if state.conn.in_transaction() {
                return Err(Error::InvalidQuery {
                    message: "BACKUP cannot run inside a transaction block".to_owned(),
                });
            }
            let vfs: Arc<dyn Vfs> = Arc::new(StdVfs::new(dest)?);
            let report = engine.backup(vfs, BackupOptions::default())?;
            let cols = vec![
                ("backup_ts".to_owned(), DataType::Int64),
                ("files".to_owned(), DataType::Int64),
                ("wal_segments".to_owned(), DataType::Int64),
                ("copied_bytes".to_owned(), DataType::Int64),
            ];
            let fmts = resolve_result_formats(&cols, result_formats);
            let rs = ResultSet::from_rows(
                cols,
                vec![vec![
                    Value::Int64(i64::try_from(report.backup_ts.get()).unwrap_or(i64::MAX)),
                    Value::Int64(i64::try_from(report.files).unwrap_or(i64::MAX)),
                    Value::Int64(i64::try_from(report.wal_segments).unwrap_or(i64::MAX)),
                    Value::Int64(i64::try_from(report.copied_bytes).unwrap_or(i64::MAX)),
                ]],
            );
            Ok(PortalResult::Rows {
                rs,
                formats: fmts,
                cursor: 0,
                tag: "BACKUP".to_owned(),
            })
        }
    }
}

fn show_value(what: &str) -> &'static str {
    if what.eq_ignore_ascii_case("server_version") {
        "15.0 (RizzDB)"
    } else if what.eq_ignore_ascii_case("transaction_isolation") {
        "repeatable read"
    } else if what.eq_ignore_ascii_case("server_encoding")
        || what.eq_ignore_ascii_case("client_encoding")
    {
        "UTF8"
    } else if what.eq_ignore_ascii_case("standard_conforming_strings")
        || what.eq_ignore_ascii_case("integer_datetimes")
    {
        "on"
    } else {
        ""
    }
}

fn execute_simple_statement(
    stream: &mut ClientStream,
    state: &mut SessionState,
    engine: &Arc<Engine>,
    stmt: &str,
) -> Result<()> {
    let trimmed = stmt.trim();
    if let Some(cmd) = parse_control_command(trimmed)? {
        let res = execute_control(state, engine, &cmd, &[])?;
        return emit_portal_result_all(stream, &mut state.row_scratch, res)
            .map_err(|e| super::io_err("pgwire_write", e));
    }
    check_not_aborted(state, false)?;
    let prepared = rizzdb_query::prepare_sql(trimmed)?;
    let res = execute_prepared_sql(state, &prepared, &[], &[])?;
    emit_portal_result_all(stream, &mut state.row_scratch, res)
        .map_err(|e| super::io_err("pgwire_write", e))
}

#[allow(clippy::disallowed_methods)] // wall-clock statement deadline at pgwire boundary
fn execute_prepared_sql(
    state: &mut SessionState,
    prepared: &PreparedSql,
    params: &[Value],
    result_formats: &[i16],
) -> Result<PortalResult> {
    check_not_aborted(state, false)?;
    let pool = state.conn.query_pool.clone();
    let deadline = state.statement_timeout.map(|d| Instant::now() + d);
    let cancel_flag = Arc::clone(&state.cancel_flag);
    let shutdown = Arc::clone(&state.shutdown);
    let disconnect_tcp = state
        .disconnect_tcp
        .as_ref()
        .and_then(|s| s.try_clone().ok());
    let disconnect_hook: Option<Box<dyn Fn() -> bool>> = Some(Box::new(move || {
        if shutdown.load(Ordering::Relaxed) {
            return true;
        }
        if let Some(ref tcp) = disconnect_tcp {
            let mut buf = [0u8; 1];
            match tcp.peek(&mut buf) {
                Ok(0) => return true,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::ConnectionReset
                            | io::ErrorKind::BrokenPipe
                            | io::ErrorKind::NotConnected
                            | io::ErrorKind::ConnectionAborted
                    ) =>
                {
                    return true;
                }
                _ => {}
            }
        }
        false
    }));
    let run = || {
        let mut exec = || {
            if let Some(tx) = state.conn.txn.as_mut() {
                prepared.execute_in_txn(tx, params)
            } else {
                prepared.execute(&state.conn.engine, params)
            }
        };
        match &pool {
            Some(p) => p.run(exec),
            None => exec(),
        }
    };
    let sql_res =
        rizzdb_query::with_query_control_hook(deadline, Some(cancel_flag), disconnect_hook, run)?;
    Ok(match sql_res {
        SqlResult::Query(rs) => {
            let fmts = resolve_result_formats(rs.columns(), result_formats);
            let tag = prepared.command_tag(Some(rs.row_count()));
            PortalResult::Rows {
                rs,
                formats: fmts,
                cursor: 0,
                tag,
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
            }
        }
        SqlResult::Affected(n) => PortalResult::Command(prepared.command_tag(Some(n))),
        SqlResult::Ddl => PortalResult::Command(prepared.command_tag(None)),
    })
}

fn emit_portal_result_all(
    stream: &mut ClientStream,
    row_scratch: &mut Vec<u8>,
    res: PortalResult,
) -> io::Result<()> {
    match res {
        PortalResult::Empty => write_empty_query(stream),
        PortalResult::Command(tag) => write_command_complete(stream, &tag),
        PortalResult::Rows {
            rs, formats, tag, ..
        } => {
            write_row_description(stream, rs.columns(), &formats)?;
            for row in rs.rows() {
                write_row_view(stream, row, &formats, row_scratch)?;
            }
            write_command_complete(stream, &tag)
        }
    }
}

fn resolve_result_formats(cols: &[(String, DataType)], requested: &[i16]) -> Vec<i16> {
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

fn handle_parse(state: &mut SessionState, body: &[u8]) -> Result<()> {
    let mut off = 0;
    let stmt_name = read_cstr(body, &mut off)?;
    let query = read_cstr(body, &mut off)?;
    let num_oids = usize::try_from(read_i16(body, &mut off)?).map_err(|_| Error::InvalidQuery {
        message: "negative parameter OID count in Parse".to_owned(),
    })?;
    let mut declared_param_oids = Vec::with_capacity(num_oids);
    for _ in 0..num_oids {
        declared_param_oids.push(read_i32(body, &mut off)?);
    }

    if !stmt_name.is_empty()
        && !state.statements.contains_key(&stmt_name)
        && state.statements.len() >= MAX_STATEMENTS_PER_CONN
    {
        return Err(Error::InvalidQuery {
            message: format!("too many prepared statements (limit {MAX_STATEMENTS_PER_CONN})"),
        });
    }

    let trimmed = query.trim().trim_end_matches(';').trim();
    let kind = if trimmed.is_empty() {
        StatementKind::Empty
    } else if let Some(cmd) = parse_control_command(trimmed)? {
        StatementKind::Control(cmd)
    } else {
        let prepared = rizzdb_query::prepare_sql(trimmed)?;
        StatementKind::Sql {
            prepared: Arc::new(prepared),
            declared_param_oids,
            cached_desc: None,
        }
    };

    state.statements.insert(stmt_name, StoredStatement { kind });
    Ok(())
}

fn describe_statement_cached(state: &mut SessionState, stmt_name: &str) -> Result<StatementDesc> {
    let cat_ver = state.current_catalog_version();
    if let Some(stmt) = state.statements.get(stmt_name) {
        match &stmt.kind {
            StatementKind::Empty => return Ok((Vec::new(), None)),
            StatementKind::Control(ControlCommand::Show(what)) => {
                return Ok((Vec::new(), Some(vec![(what.clone(), DataType::Text)])));
            }
            StatementKind::Control(ControlCommand::Backup(_)) => {
                return Ok((
                    Vec::new(),
                    Some(vec![
                        ("backup_ts".to_owned(), DataType::Int64),
                        ("files".to_owned(), DataType::Int64),
                        ("wal_segments".to_owned(), DataType::Int64),
                        ("copied_bytes".to_owned(), DataType::Int64),
                    ]),
                ));
            }
            StatementKind::Control(_) => return Ok((Vec::new(), None)),
            StatementKind::Sql {
                cached_desc: Some((v, _, desc)),
                ..
            } if *v == cat_ver => {
                return Ok(desc.clone());
            }
            StatementKind::Sql { .. } => {}
        }
    } else {
        return Err(Error::InvalidQuery {
            message: format!("prepared statement {stmt_name:?} does not exist"),
        });
    }

    let (prepared, declared_param_oids) = match &state.statements[stmt_name].kind {
        StatementKind::Sql {
            prepared,
            declared_param_oids,
            ..
        } => (Arc::clone(prepared), declared_param_oids.clone()),
        _ => unreachable!("handled above"),
    };

    let desc: PreparedDescription = if let Some(tx) = state.conn.txn.as_ref() {
        prepared.describe(tx)?
    } else {
        let ro = state.conn.engine.begin_read_only();
        prepared.describe(&ro)?
    };
    let n = desc.param_types.len().max(declared_param_oids.len());
    let mut oids = Vec::with_capacity(n);
    for idx in 0..n {
        let decl = declared_param_oids.get(idx).copied().unwrap_or(0);
        let oid = if decl != 0 {
            decl
        } else {
            desc.param_types
                .get(idx)
                .copied()
                .flatten()
                .map_or(25, DataType::pg_oid)
        };
        oids.push(oid);
    }
    let result: StatementDesc = (oids, desc.columns);
    if let Some(StoredStatement {
        kind: StatementKind::Sql { cached_desc, .. },
    }) = state.statements.get_mut(stmt_name)
    {
        *cached_desc = Some((cat_ver, desc.param_types, result.clone()));
    }
    Ok(result)
}

fn handle_bind(state: &mut SessionState, body: &[u8]) -> Result<()> {
    let mut off = 0;
    let portal_name = read_cstr(body, &mut off)?;
    let stmt_name = read_cstr(body, &mut off)?;

    let num_param_fmts =
        usize::try_from(read_i16(body, &mut off)?).map_err(|_| Error::InvalidQuery {
            message: "negative param format count in Bind".to_owned(),
        })?;
    let mut param_fmts = Vec::with_capacity(num_param_fmts);
    for _ in 0..num_param_fmts {
        param_fmts.push(read_i16(body, &mut off)?);
    }

    let num_params =
        usize::try_from(read_i16(body, &mut off)?).map_err(|_| Error::InvalidQuery {
            message: "negative param count in Bind".to_owned(),
        })?;
    let mut raw_params: Vec<Option<&[u8]>> = Vec::with_capacity(num_params);
    for _ in 0..num_params {
        let len = read_i32(body, &mut off)?;
        if len < 0 {
            raw_params.push(None);
        } else {
            let len = len as usize;
            let end = off + len;
            let slice = body.get(off..end).ok_or_else(|| Error::InvalidQuery {
                message: "truncated parameter bytes in Bind".to_owned(),
            })?;
            off = end;
            raw_params.push(Some(slice));
        }
    }

    let num_result_fmts =
        usize::try_from(read_i16(body, &mut off)?).map_err(|_| Error::InvalidQuery {
            message: "negative result format count in Bind".to_owned(),
        })?;
    let mut result_formats = Vec::with_capacity(num_result_fmts);
    for _ in 0..num_result_fmts {
        result_formats.push(read_i16(body, &mut off)?);
    }

    if !portal_name.is_empty()
        && !state.portals.contains_key(&portal_name)
        && state.portals.len() >= MAX_PORTALS_PER_CONN
    {
        return Err(Error::InvalidQuery {
            message: format!("too many open portals (limit {MAX_PORTALS_PER_CONN})"),
        });
    }

    if !state.statements.contains_key(&stmt_name) {
        return Err(Error::InvalidQuery {
            message: format!("prepared statement {stmt_name:?} does not exist"),
        });
    }

    let mut params = Vec::with_capacity(raw_params.len());
    if !raw_params.is_empty() {
        let cat_ver = state.current_catalog_version();
        let need_describe = matches!(
            state.statements.get(&stmt_name),
            Some(StoredStatement {
                kind: StatementKind::Sql { cached_desc, .. },
            }) if !matches!(cached_desc, Some((v, _, _)) if *v == cat_ver)
        );
        if need_describe {
            let _ = describe_statement_cached(state, &stmt_name);
        }
        let (declared_oids, inferred_types): (&[i32], &[Option<DataType>]) =
            match &state.statements[&stmt_name].kind {
                StatementKind::Sql {
                    declared_param_oids,
                    cached_desc: Some((v, param_types, _)),
                    ..
                } if *v == cat_ver => (declared_param_oids.as_slice(), param_types.as_slice()),
                StatementKind::Sql {
                    declared_param_oids,
                    ..
                } => (declared_param_oids.as_slice(), &[]),
                _ => (&[], &[]),
            };
        for (idx, raw) in raw_params.iter().enumerate() {
            let fmt = match param_fmts.as_slice() {
                [] => 0,
                [single] => *single,
                many => many.get(idx).copied().unwrap_or(0),
            };
            let oid = declared_oids.get(idx).copied().unwrap_or(0);
            let inferred = inferred_types.get(idx).copied().flatten();
            params.push(decode_param(*raw, fmt, oid, inferred)?);
        }
    }

    state.portals.insert(
        portal_name,
        StoredPortal {
            stmt_name,
            params,
            result_formats,
            executed: None,
        },
    );
    Ok(())
}

fn handle_describe(stream: &mut ClientStream, state: &mut SessionState, body: &[u8]) -> Result<()> {
    let kind = *body.first().ok_or_else(|| Error::InvalidQuery {
        message: "empty Describe message".to_owned(),
    })?;
    let mut off = 1;
    let name = read_cstr(body, &mut off)?;
    match kind {
        b'S' => {
            let (param_oids, columns) = describe_statement_cached(state, &name)?;
            write_param_description(stream, &param_oids)
                .map_err(|e| super::io_err("pgwire_write", e))?;
            match columns {
                Some(cols) => {
                    let text_fmts = vec![0i16; cols.len()];
                    write_row_description(stream, &cols, &text_fmts)
                        .map_err(|e| super::io_err("pgwire_write", e))?;
                }
                None => write_no_data(stream).map_err(|e| super::io_err("pgwire_write", e))?,
            }
            Ok(())
        }
        b'P' => {
            let (stmt_name, result_formats) = state
                .portals
                .get(&name)
                .map(|p| (p.stmt_name.clone(), p.result_formats.clone()))
                .ok_or_else(|| Error::InvalidQuery {
                    message: format!("portal {name:?} does not exist"),
                })?;
            let (_, columns) = describe_statement_cached(state, &stmt_name)?;
            match columns {
                Some(cols) => {
                    let fmts = resolve_result_formats(&cols, &result_formats);
                    write_row_description(stream, &cols, &fmts)
                        .map_err(|e| super::io_err("pgwire_write", e))?;
                }
                None => write_no_data(stream).map_err(|e| super::io_err("pgwire_write", e))?,
            }
            Ok(())
        }
        other => Err(Error::InvalidQuery {
            message: format!("invalid Describe target '{}'", other as char),
        }),
    }
}

fn handle_execute(
    stream: &mut ClientStream,
    state: &mut SessionState,
    runtime: &ServerRuntime,
    body: &[u8],
) -> Result<()> {
    let mut off = 0;
    let portal_name = read_cstr(body, &mut off)?;
    let max_rows = read_i32(body, &mut off)?;
    let max_rows = if max_rows <= 0 {
        usize::MAX
    } else {
        max_rows as usize
    };

    runtime
        .metrics
        .queries_total
        .fetch_add(1, Ordering::Relaxed);

    // Take portal out temporarily so we can mutate `state.conn` cleanly, then re-insert if suspended.
    let mut portal = state
        .portals
        .remove(&portal_name)
        .ok_or_else(|| Error::InvalidQuery {
            message: format!("portal {portal_name:?} does not exist"),
        })?;

    if portal.executed.is_none() {
        let exec_res = match state.statements.get(&portal.stmt_name) {
            None => Err(Error::InvalidQuery {
                message: format!("prepared statement {:?} does not exist", portal.stmt_name),
            }),
            Some(StoredStatement {
                kind: StatementKind::Empty,
            }) => Ok(PortalResult::Empty),
            Some(StoredStatement {
                kind: StatementKind::Control(cmd),
            }) => {
                let cmd = cmd.clone();
                execute_control(state, &runtime.engine, &cmd, &portal.result_formats)
            }
            Some(StoredStatement {
                kind: StatementKind::Sql { prepared, .. },
            }) => {
                let prepared = Arc::clone(prepared);
                execute_prepared_sql(state, &prepared, &portal.params, &portal.result_formats)
            }
        };
        match exec_res {
            Ok(res) => portal.executed = Some(res),
            Err(err) => {
                state.portals.insert(portal_name, portal);
                return Err(err);
            }
        }
    }

    let mut done = true;
    match portal.executed.as_mut().expect("populated above") {
        PortalResult::Empty => {
            write_empty_query(stream).map_err(|e| super::io_err("pgwire_write", e))?;
        }
        PortalResult::Command(tag) => {
            write_command_complete(stream, tag).map_err(|e| super::io_err("pgwire_write", e))?;
        }
        PortalResult::Rows {
            rs,
            formats,
            cursor,
            tag,
        } => {
            let total = rs.row_count();
            let remaining = total.saturating_sub(*cursor);
            let take = remaining.min(max_rows);
            for row in rs.rows().skip(*cursor).take(take) {
                write_row_view(stream, row, formats, &mut state.row_scratch)
                    .map_err(|e| super::io_err("pgwire_write", e))?;
            }
            *cursor += take;
            if *cursor < total {
                write_portal_suspended(stream).map_err(|e| super::io_err("pgwire_write", e))?;
                done = false;
            } else {
                write_command_complete(stream, tag)
                    .map_err(|e| super::io_err("pgwire_write", e))?;
            }
        }
    }

    if !done {
        state.portals.insert(portal_name, portal);
    }
    Ok(())
}

fn handle_close(state: &mut SessionState, body: &[u8]) -> Result<()> {
    let kind = *body.first().ok_or_else(|| Error::InvalidQuery {
        message: "empty Close message".to_owned(),
    })?;
    let mut off = 1;
    let name = read_cstr(body, &mut off)?;
    match kind {
        b'S' => {
            state.statements.remove(&name);
            Ok(())
        }
        b'P' => {
            state.portals.remove(&name);
            Ok(())
        }
        other => Err(Error::InvalidQuery {
            message: format!("invalid Close target '{}'", other as char),
        }),
    }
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
