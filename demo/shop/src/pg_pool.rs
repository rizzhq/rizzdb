//! Synchronous PostgreSQL v3.0 wire-protocol client pool with TLS (`rustls`) and
//! `SCRAM-SHA-256` / `SCRAM-SHA-256-PLUS` authentication for decoupled `demo-shop` → `rizzdb-server`.
#![allow(clippy::disallowed_methods)] // network client at application boundary

use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Maximum accepted single backend `pgwire` frame payload length (16 MiB) so a malformed or hostile
/// frame header cannot trigger an unbounded multi-gigabyte `Vec` allocation.
const MAX_PGWIRE_FRAME_BYTES: usize = 16 * 1024 * 1024;
/// Maximum cumulative `DataRow` payload bytes buffered by an unbounded internal query (`32 MiB`).
const MAX_PGWIRE_RESULT_BYTES: usize = 32 * 1024 * 1024;
/// Maximum cumulative `DataRow` payload bytes buffered by a row-capped query (`max_rows > 0`,
/// `4 MiB`), preventing `200 * multi-MiB` wide-row OOM amplification in `/api/sql`.
const MAX_BOUNDED_QUERY_RESULT_BYTES: usize = 4 * 1024 * 1024;

use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName};
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};

/// Parsed PostgreSQL connection configuration (`postgres://user:pass@host:port/db?sslmode=...`).
#[derive(Clone, Debug)]
pub struct PgConfig {
    /// Server host name or IP address.
    pub host: String,
    /// Server TCP port (default `5432`).
    pub port: u16,
    /// PostgreSQL user name.
    pub user: String,
    /// Optional password for `SCRAM-SHA-256` / `SCRAM-SHA-256-PLUS` / cleartext auth.
    pub password: Option<String>,
    /// Database name.
    pub database: String,
    /// Optional PostgreSQL startup `options` string (e.g. `"-c statement_timeout=5s"`).
    pub options: Option<String>,
    /// When `true`, `PooledConn::drop` unconditionally executes `DISCARD ALL` before returning a
    /// connection to the idle pool (and closes the socket if reset fails).
    pub reset_session_on_return: bool,
    /// Whether to require TLS (`sslmode=require|verify-ca|verify-full`).
    pub require_tls: bool,
    /// Whether to attempt TLS upgrade (`sslmode != disable`).
    pub prefer_tls: bool,
    /// Optional PEM CA certificate file for verifying the server certificate.
    pub ca_file: Option<PathBuf>,
    /// Maximum pooled connections.
    pub pool_size: usize,
}

impl PgConfig {
    /// Parses a `postgres://` or `postgresql://` connection URL.
    pub fn parse_url(url: &str) -> Result<Self, String> {
        let rest = url
            .strip_prefix("postgres://")
            .or_else(|| url.strip_prefix("postgresql://"))
            .ok_or_else(|| {
                "DATABASE_URL must start with postgres:// or postgresql://".to_owned()
            })?;

        let (authority_path, query) = match rest.split_once('?') {
            Some((a, q)) => (a, Some(q)),
            None => (rest, None),
        };
        let (authority, path) = match authority_path.split_once('/') {
            Some((a, p)) => (a, p),
            None => (authority_path, "rizzdb"),
        };
        let (userinfo, hostport) = match authority.rsplit_once('@') {
            Some((u, h)) => (Some(u), h),
            None => (None, authority),
        };
        let (user, password) = match userinfo {
            Some(u) => match u.split_once(':') {
                Some((usr, pw)) => (pct_decode(usr), Some(pct_decode(pw))),
                None => (pct_decode(u), None),
            },
            None => ("rizzdb".to_owned(), None),
        };
        let (host, port) = match hostport.rsplit_once(':') {
            Some((h, p)) => {
                let port = p
                    .parse::<u16>()
                    .map_err(|_| format!("invalid port in DATABASE_URL: {p:?}"))?;
                (h.to_owned(), port)
            }
            None => (hostport.to_owned(), 5432),
        };
        if host.is_empty() {
            return Err("missing host in DATABASE_URL".to_owned());
        }
        let database = if path.is_empty() {
            "rizzdb".to_owned()
        } else {
            pct_decode(path)
        };

        let mut require_tls = false;
        let mut prefer_tls = true;
        let mut options: Option<String> = None;
        let mut ca_file = std::env::var("RIZZDB_TLS_CA").ok().map(PathBuf::from);
        if let Some(q) = query {
            for pair in q.split('&') {
                if let Some((k, v)) = pair.split_once('=') {
                    match k {
                        "sslmode" => match v {
                            "disable" => {
                                require_tls = false;
                                prefer_tls = false;
                            }
                            "prefer" | "allow" => {
                                require_tls = false;
                                prefer_tls = true;
                            }
                            "require" | "verify-ca" | "verify-full" => {
                                require_tls = true;
                                prefer_tls = true;
                            }
                            other => return Err(format!("unsupported sslmode={other:?}")),
                        },
                        "sslrootcert" if !v.is_empty() => {
                            ca_file = Some(PathBuf::from(pct_decode(v)));
                        }
                        "options" if !v.is_empty() => {
                            options = Some(pct_decode(v));
                        }
                        _ => {}
                    }
                }
            }
        }
        let pool_size = std::env::var("RIZZDB_PG_POOL_SIZE")
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
            .filter(|&n| n > 0 && n <= 64)
            .unwrap_or(8);

        Ok(Self {
            host,
            port,
            user,
            password,
            database,
            options,
            reset_session_on_return: false,
            require_tls,
            prefer_tls,
            ca_file,
            pool_size,
        })
    }

    /// Appends startup `-c` option tokens without overwriting existing `options`.
    #[must_use]
    pub fn with_appended_options(mut self, extra: &str) -> Self {
        let extra = extra.trim();
        if !extra.is_empty() {
            self.options = Some(match self.options.take() {
                Some(existing) if !existing.trim().is_empty() => {
                    format!("{} {extra}", existing.trim())
                }
                _ => extra.to_owned(),
            });
        }
        self
    }
}

fn pct_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(v) = u8::from_str_radix(hex, 16)
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A single row returned from a PostgreSQL wire-protocol query (text-format cells).
#[derive(Clone, Debug)]
pub struct PgRow {
    columns: Arc<Vec<String>>,
    cells: Vec<Option<String>>,
}

impl PgRow {
    /// Returns the raw text value of column `name`, or `None` if SQL `NULL`.
    pub fn get_str(&self, name: &str) -> Option<&str> {
        let idx = self.columns.iter().position(|c| c == name)?;
        self.cells.get(idx)?.as_deref()
    }

    /// Returns column `name` parsed as `i64`.
    pub fn get_i64(&self, name: &str) -> Option<i64> {
        self.get_str(name)?.parse::<i64>().ok()
    }

    /// Returns column `name` parsed as `f64`.
    pub fn get_f64(&self, name: &str) -> Option<f64> {
        self.get_str(name)?.parse::<f64>().ok()
    }

    /// Returns column `name` parsed as `bool` (`t`/`true`/`1`).
    pub fn get_bool(&self, name: &str) -> Option<bool> {
        match self.get_str(name)? {
            "t" | "true" | "1" => Some(true),
            "f" | "false" | "0" => Some(false),
            _ => None,
        }
    }

    /// Returns column at ordinal `idx`.
    pub fn col(&self, idx: usize) -> Option<&str> {
        self.cells.get(idx)?.as_deref()
    }

    /// Column names for this row.
    pub fn columns(&self) -> &[String] {
        &self.columns
    }
}

/// Columnar result set returned by a pgwire query.
#[derive(Clone, Debug)]
pub struct PgResult {
    /// Column names in order.
    pub columns: Arc<Vec<String>>,
    /// Decoded rows.
    pub rows: Vec<PgRow>,
    /// Command completion tag (e.g. `"SELECT 5"`, `"UPDATE 1"`).
    pub tag: String,
}

/// Bounded Extended Query result set preserving `Describe('P')` and `PortalSuspended` metadata.
#[derive(Clone, Debug)]
pub struct PgBoundedResult {
    /// Column names in order.
    pub columns: Arc<Vec<String>>,
    /// Decoded rows (up to `max_rows`).
    pub rows: Vec<PgRow>,
    /// Command completion tag (empty when `suspended == true`).
    pub tag: String,
    /// Whether `Execute` paused at `max_rows` and emitted `PortalSuspended` (`'s'`).
    pub suspended: bool,
    /// Whether `Describe('P')` emitted `NoData` (`'n'`, non-row-returning command).
    pub no_data: bool,
    /// Whether `Execute` emitted `EmptyQueryResponse` (`'I'`).
    pub empty_query: bool,
}

enum WireStream {
    Plain(TcpStream),
    Tls(Box<StreamOwned<ClientConnection, TcpStream>>),
}

impl Read for WireStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.read(buf),
            Self::Tls(s) => s.read(buf),
        }
    }
}

impl Write for WireStream {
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

/// A single authenticated PostgreSQL v3 connection with `ReadyForQuery` state tracking.
pub struct PgConn {
    stream: WireStream,
    broken: bool,
    tx_state: u8,
    dirty_session: bool,
}

impl PgConn {
    fn connect(cfg: &PgConfig) -> Result<Self, String> {
        if cfg.user.as_bytes().contains(&0)
            || cfg.database.as_bytes().contains(&0)
            || cfg
                .options
                .as_deref()
                .is_some_and(|o| o.as_bytes().contains(&0))
        {
            return Err("PostgreSQL startup parameter contains NUL byte".to_owned());
        }
        let addrs: Vec<_> = (cfg.host.as_str(), cfg.port)
            .to_socket_addrs()
            .map_err(|e| format!("resolve {}:{}: {e}", cfg.host, cfg.port))?
            .collect();
        if addrs.is_empty() {
            return Err(format!(
                "resolve {}:{}: no addresses returned",
                cfg.host, cfg.port
            ));
        }
        let mut last_err = None;
        let mut connected = None;
        for addr in addrs {
            match TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) {
                Ok(s) => {
                    connected = Some(s);
                    break;
                }
                Err(e) => last_err = Some(e),
            }
        }
        let mut tcp = connected.ok_or_else(|| {
            let err = last_err
                .map(|e| e.to_string())
                .unwrap_or_else(|| "unreachable".to_owned());
            format!("connect {}:{}: {err}", cfg.host, cfg.port)
        })?;
        let _ = tcp.set_nodelay(true);
        let _ = tcp.set_read_timeout(Some(Duration::from_secs(30)));
        let _ = tcp.set_write_timeout(Some(Duration::from_secs(30)));

        let mut leaf_cert_hash: Option<[u8; 32]> = None;
        let mut stream = if cfg.prefer_tls {
            let mut req = [0u8; 8];
            req[0..4].copy_from_slice(&8_i32.to_be_bytes());
            req[4..8].copy_from_slice(&80_877_103_i32.to_be_bytes());
            tcp.write_all(&req)
                .map_err(|e| format!("SSLRequest: {e}"))?;
            tcp.flush().map_err(|e| format!("SSLRequest flush: {e}"))?;
            let mut reply = [0u8; 1];
            tcp.read_exact(&mut reply)
                .map_err(|e| format!("SSLRequest reply: {e}"))?;
            if reply[0] == b'S' {
                let tls_cfg = build_tls_client_config(cfg.ca_file.as_deref())?;
                let server_name = ServerName::try_from(cfg.host.clone())
                    .or_else(|_| ServerName::try_from("localhost".to_owned()))
                    .map_err(|e| format!("invalid TLS server name: {e}"))?;
                let conn = ClientConnection::new(tls_cfg, server_name)
                    .map_err(|e| format!("TLS client init: {e}"))?;
                let mut tls = StreamOwned::new(conn, tcp);
                while tls.conn.is_handshaking() {
                    tls.conn
                        .complete_io(&mut tls.sock)
                        .map_err(|e| format!("TLS handshake: {e}"))?;
                }
                if let Some(cert) = tls.conn.peer_certificates().and_then(|c| c.first()) {
                    leaf_cert_hash = Some(sha256(cert.as_ref()));
                }
                WireStream::Tls(Box::new(tls))
            } else if cfg.require_tls {
                return Err("server declined TLS but sslmode=require".to_owned());
            } else {
                WireStream::Plain(tcp)
            }
        } else {
            WireStream::Plain(tcp)
        };

        // Send StartupMessage (protocol 3.0).
        let mut body = Vec::new();
        body.extend_from_slice(&196_608_i32.to_be_bytes());
        body.extend_from_slice(b"user\0");
        body.extend_from_slice(cfg.user.as_bytes());
        body.push(0);
        body.extend_from_slice(b"database\0");
        body.extend_from_slice(cfg.database.as_bytes());
        body.push(0);
        body.extend_from_slice(b"application_name\0rizzdb-demo-shop\0");
        if let Some(opts) = cfg.options.as_deref().filter(|s| !s.is_empty()) {
            body.extend_from_slice(b"options\0");
            body.extend_from_slice(opts.as_bytes());
            body.push(0);
        }
        body.push(0);
        let len = i32::try_from(body.len() + 4).map_err(|_| "startup too long".to_owned())?;
        stream
            .write_all(&len.to_be_bytes())
            .and_then(|()| stream.write_all(&body))
            .and_then(|()| stream.flush())
            .map_err(|e| format!("startup write: {e}"))?;

        let mut client_first_bare = String::new();
        let mut cb_b64 = "biws".to_owned();
        let mut expected_server_sig: Option<[u8; 32]> = None;

        loop {
            let (tag, frame) = read_frame(&mut stream).map_err(|e| format!("auth read: {e}"))?;
            match tag {
                b'R' => {
                    if frame.len() < 4 {
                        return Err("truncated auth frame".to_owned());
                    }
                    let code = i32::from_be_bytes(frame[0..4].try_into().unwrap_or([0; 4]));
                    match code {
                        0 => {}
                        3 => {
                            let mut pw = cfg.password.as_deref().unwrap_or("").as_bytes().to_vec();
                            pw.push(0);
                            write_frame(&mut stream, b'p', &pw)
                                .map_err(|e| format!("pw write: {e}"))?;
                        }
                        10 => {
                            let mechs = std::str::from_utf8(&frame[4..]).unwrap_or("");
                            let use_plus = leaf_cert_hash.is_some()
                                && mechs.split('\0').any(|m| m == "SCRAM-SHA-256-PLUS");
                            let nonce = make_client_nonce();
                            client_first_bare = format!("n=,r={nonce}");
                            let (mech, gs2) = if let (true, Some(h)) = (use_plus, leaf_cert_hash) {
                                let mut raw = b"p=tls-server-end-point,,".to_vec();
                                raw.extend_from_slice(&h);
                                cb_b64 = b64_encode(&raw);
                                (&b"SCRAM-SHA-256-PLUS\0"[..], "p=tls-server-end-point,,")
                            } else {
                                cb_b64 = "biws".to_owned();
                                (&b"SCRAM-SHA-256\0"[..], "n,,")
                            };
                            let cfirst = format!("{gs2}{client_first_bare}");
                            let mut init = Vec::new();
                            init.extend_from_slice(mech);
                            init.extend_from_slice(
                                &i32::try_from(cfirst.len()).unwrap_or(0).to_be_bytes(),
                            );
                            init.extend_from_slice(cfirst.as_bytes());
                            write_frame(&mut stream, b'p', &init)
                                .map_err(|e| format!("sasl init write: {e}"))?;
                        }
                        11 => {
                            let sfirst = std::str::from_utf8(&frame[4..])
                                .map_err(|_| "non-UTF8 SCRAM server-first".to_owned())?;
                            let (cfinal, server_sig) = scram_client_final(
                                &client_first_bare,
                                sfirst,
                                cfg.password.as_deref().unwrap_or(""),
                                &cb_b64,
                            )?;
                            expected_server_sig = Some(server_sig);
                            write_frame(&mut stream, b'p', cfinal.as_bytes())
                                .map_err(|e| format!("sasl final write: {e}"))?;
                        }
                        12 => {
                            let sfinal = std::str::from_utf8(&frame[4..])
                                .map_err(|_| "non-UTF8 SCRAM server-final".to_owned())?;
                            let got = sfinal
                                .strip_prefix("v=")
                                .and_then(b64_decode)
                                .ok_or_else(|| "invalid SCRAM server-final".to_owned())?;
                            if expected_server_sig.as_ref().map(|s| s.as_slice())
                                != Some(got.as_slice())
                            {
                                return Err("SCRAM server signature mismatch".to_owned());
                            }
                        }
                        other => return Err(format!("unsupported pgwire auth code {other}")),
                    }
                }
                b'E' => return Err(format!("pgwire auth failed: {}", parse_pg_error(&frame))),
                b'Z' => {
                    let tx_state = frame.first().copied().unwrap_or(b'E');
                    if tx_state != b'I' {
                        return Err(format!(
                            "unexpected post-startup ReadyForQuery status: {tx_state:?}"
                        ));
                    }
                    return Ok(Self {
                        stream,
                        broken: false,
                        tx_state: b'I',
                        dirty_session: false,
                    });
                }
                _ => {}
            }
        }
    }

    /// Current PostgreSQL `ReadyForQuery` status byte (`b'I'`, `b'T'`, or `b'E'`).
    #[must_use]
    pub fn tx_state(&self) -> u8 {
        self.tx_state
    }

    /// Executes a SQL statement using Simple Query (`Q`) and returns all rows.
    pub fn query(&mut self, sql: &str) -> Result<PgResult, String> {
        if sql.as_bytes().contains(&0) {
            return Err("SQL statement must not contain NUL byte".to_owned());
        }
        self.tx_state = b'E';
        let mut body = Vec::with_capacity(sql.len() + 1);
        body.extend_from_slice(sql.as_bytes());
        body.push(0);
        if let Err(e) = write_frame(&mut self.stream, b'Q', &body) {
            self.broken = true;
            return Err(format!("pgwire write failed: {e}"));
        }
        let bounded = self.read_until_ready(MAX_PGWIRE_RESULT_BYTES)?;
        Ok(PgResult {
            columns: bounded.columns,
            rows: bounded.rows,
            tag: bounded.tag,
        })
    }

    /// Executes a parameterized SQL statement using Extended Query (`Parse`/`Bind`/`Execute`/`Sync`).
    pub fn query_params(&mut self, sql: &str, params: &[Option<&str>]) -> Result<PgResult, String> {
        let bounded = self.query_extended_bounded(sql, params, 0)?;
        Ok(PgResult {
            columns: bounded.columns,
            rows: bounded.rows,
            tag: bounded.tag,
        })
    }

    /// Executes a single SQL statement via Extended Query (`Parse` -> `Bind` -> `Describe('P')` ->
    /// `Execute(max_rows)` -> `Close('P', "")` -> `Close('S', "")` -> `Sync`) in a single network
    /// round-trip.
    ///
    /// Extended Query `Parse` rejects multi-statement strings at the protocol boundary (`42601`),
    /// `Execute(max_rows)` pulls at most `max_rows` rows from a streaming server portal without
    /// materializing large tables, and `Close('P', "")` + `Close('S', "")` + `Sync` immediately
    /// release the unnamed portal and prepared statement before `ReadyForQuery`.
    pub fn query_extended_bounded(
        &mut self,
        sql: &str,
        params: &[Option<&str>],
        max_rows: i32,
    ) -> Result<PgBoundedResult, String> {
        if max_rows < 0 {
            return Err("max_rows must be non-negative".to_owned());
        }
        if sql.as_bytes().contains(&0) {
            return Err("SQL statement must not contain NUL byte".to_owned());
        }
        let param_count =
            i16::try_from(params.len()).map_err(|_| "too many bind parameters".to_owned())?;
        self.tx_state = b'E';

        let mut pbody = Vec::with_capacity(sql.len() + 4);
        pbody.push(0); // unnamed statement
        pbody.extend_from_slice(sql.as_bytes());
        pbody.push(0);
        pbody.extend_from_slice(&0_i16.to_be_bytes());

        let mut bbody = Vec::new();
        bbody.push(0); // unnamed portal
        bbody.push(0); // unnamed statement
        bbody.extend_from_slice(&0_i16.to_be_bytes()); // text param format
        bbody.extend_from_slice(&param_count.to_be_bytes());
        for p in params {
            match p {
                None => bbody.extend_from_slice(&(-1_i32).to_be_bytes()),
                Some(s) => {
                    let b = s.as_bytes();
                    let plen = i32::try_from(b.len())
                        .map_err(|_| "bind parameter too large".to_owned())?;
                    bbody.extend_from_slice(&plen.to_be_bytes());
                    bbody.extend_from_slice(b);
                }
            }
        }
        bbody.extend_from_slice(&0_i16.to_be_bytes()); // text result format

        let dbody = b"P\0";
        let mut ebody = [0u8; 5];
        ebody[0] = 0; // unnamed portal
        ebody[1..5].copy_from_slice(&max_rows.to_be_bytes());
        let cpbody = b"P\0"; // close unnamed portal (even inside explicit txns)
        let csbody = b"S\0"; // close unnamed prepared statement

        let res = write_frame_no_flush(&mut self.stream, b'P', &pbody)
            .and_then(|()| write_frame_no_flush(&mut self.stream, b'B', &bbody))
            .and_then(|()| write_frame_no_flush(&mut self.stream, b'D', dbody))
            .and_then(|()| write_frame_no_flush(&mut self.stream, b'E', &ebody))
            .and_then(|()| write_frame_no_flush(&mut self.stream, b'C', cpbody))
            .and_then(|()| write_frame_no_flush(&mut self.stream, b'C', csbody))
            .and_then(|()| write_frame(&mut self.stream, b'S', &[]));
        if let Err(e) = res {
            self.broken = true;
            return Err(format!("pgwire extended write failed: {e}"));
        }
        let max_bytes = if max_rows > 0 {
            MAX_BOUNDED_QUERY_RESULT_BYTES
        } else {
            MAX_PGWIRE_RESULT_BYTES
        };
        self.read_until_ready(max_bytes)
    }

    fn read_until_ready(&mut self, max_result_bytes: usize) -> Result<PgBoundedResult, String> {
        let mut columns = Arc::new(Vec::new());
        let mut rows = Vec::new();
        let mut total_row_bytes = 0usize;
        let mut tag = String::new();
        let mut suspended = false;
        let mut no_data = false;
        let mut empty_query = false;
        let mut err: Option<String> = None;

        loop {
            let (mtag, frame) = match read_frame(&mut self.stream) {
                Ok(f) => f,
                Err(e) => {
                    self.broken = true;
                    return Err(format!("pgwire read failed: {e}"));
                }
            };
            match mtag {
                b'T' => {
                    if frame.len() >= 2 {
                        let ncols = i16::from_be_bytes([frame[0], frame[1]]).max(0) as usize;
                        let mut cols = Vec::with_capacity(ncols.min(frame.len() / 19));
                        let mut off = 2;
                        for _ in 0..ncols {
                            if let Some(rel) = frame
                                .get(off..)
                                .and_then(|s| s.iter().position(|&b| b == 0))
                            {
                                cols.push(
                                    String::from_utf8_lossy(&frame[off..off + rel]).into_owned(),
                                );
                                off = off.saturating_add(rel).saturating_add(19);
                            } else {
                                break;
                            }
                        }
                        columns = Arc::new(cols);
                    }
                }
                b'n' => {
                    no_data = true;
                    self.dirty_session = true;
                }
                b'I' => {
                    empty_query = true;
                }
                b's' => {
                    suspended = true;
                }
                b'S' => {
                    self.dirty_session = true;
                }
                b'D' => {
                    if err.is_none() {
                        total_row_bytes = total_row_bytes.saturating_add(frame.len());
                        if total_row_bytes > max_result_bytes {
                            rows.clear();
                            rows.shrink_to_fit();
                            err = Some(format!(
                                "result set exceeds maximum response size ({max_result_bytes} bytes)"
                            ));
                        } else if frame.len() >= 2 {
                            let ncols = i16::from_be_bytes([frame[0], frame[1]]).max(0) as usize;
                            let mut cells = Vec::with_capacity(ncols.min(frame.len() / 4));
                            let mut off = 2;
                            for _ in 0..ncols {
                                if off + 4 > frame.len() {
                                    break;
                                }
                                let flen = i32::from_be_bytes(
                                    frame[off..off + 4].try_into().unwrap_or([0; 4]),
                                );
                                off += 4;
                                if flen < 0 {
                                    cells.push(None);
                                } else {
                                    let n = flen as usize;
                                    let end = off.saturating_add(n).min(frame.len());
                                    cells.push(Some(
                                        String::from_utf8_lossy(&frame[off..end]).into_owned(),
                                    ));
                                    off = end;
                                }
                            }
                            rows.push(PgRow {
                                columns: Arc::clone(&columns),
                                cells,
                            });
                        }
                    }
                }
                b'C' => {
                    tag = String::from_utf8_lossy(&frame)
                        .trim_end_matches('\0')
                        .to_owned();
                }
                b'E' => {
                    err = Some(parse_pg_error(&frame));
                }
                b'Z' => {
                    match frame.first().copied() {
                        Some(st @ (b'I' | b'T' | b'E')) => self.tx_state = st,
                        _ => {
                            self.broken = true;
                            return Err("invalid ReadyForQuery status byte".to_owned());
                        }
                    }
                    break;
                }
                _ => {}
            }
        }
        if let Some(e) = err {
            return Err(e);
        }
        Ok(PgBoundedResult {
            columns,
            rows,
            tag,
            suspended,
            no_data,
            empty_query,
        })
    }

    /// Ensures the connection is idle (`tx_state == b'I'`) and free of leaked session state before
    /// returning to [`PgPool`]. Mirrors PgBouncer server release hygiene: any socket left in `'T'`
    /// or `'E'` is rolled back, dirty/untrusted sessions run `DISCARD ALL`, and any failure closes
    /// the underlying socket instead of poisoning subsequent borrowers.
    fn sanitize_before_return(&mut self, force_reset: bool) -> bool {
        if self.broken {
            return false;
        }
        if self.tx_state != b'I'
            && (self.query("ROLLBACK").is_err() || self.broken || self.tx_state != b'I')
        {
            self.broken = true;
            return false;
        }
        if self.dirty_session || force_reset {
            if self.query("DISCARD ALL").is_err() || self.broken || self.tx_state != b'I' {
                self.broken = true;
                return false;
            }
            self.dirty_session = false;
        }
        !self.broken && self.tx_state == b'I'
    }
}

/// Thread-safe bounded connection pool to an external `rizzdb-server` over `pgwire`.
pub struct PgPool {
    cfg: PgConfig,
    idle: Mutex<Vec<PgConn>>,
    in_use: Mutex<usize>,
    cvar: Condvar,
}

impl PgPool {
    /// Creates a pool without opening any TCP connection up front.
    ///
    /// Connections are established lazily on first [`Self::get`] / [`Self::query`], allowing an
    /// HTTP server to bind its port immediately even if `rizzdb-server` is still starting up.
    pub fn new_lazy(cfg: PgConfig) -> Self {
        Self {
            cfg,
            idle: Mutex::new(Vec::new()),
            in_use: Mutex::new(0),
            cvar: Condvar::new(),
        }
    }

    /// Creates a new pool and verifies connectivity with an initial `SELECT 1` probe.
    pub fn connect(cfg: PgConfig) -> Result<Self, String> {
        let pool = Self::new_lazy(cfg);
        let _ = pool.query("SELECT 1")?;
        Ok(pool)
    }

    /// Maximum concurrent `pgwire` connections configured for this pool.
    #[must_use]
    pub fn max_conns(&self) -> usize {
        self.cfg.pool_size
    }

    /// Drops all idle sockets from the pool (e.g. after detecting a server restart).
    pub fn discard_idle(&self) {
        let mut idle = self.idle.lock().unwrap_or_else(|e| e.into_inner());
        idle.clear();
    }

    /// Borrows a pooled connection, creating one up to `pool_size` or waiting until one returns.
    pub fn get(&self) -> Result<PooledConn<'_>, String> {
        let mut used = self.in_use.lock().unwrap_or_else(|e| e.into_inner());
        while *used >= self.cfg.pool_size {
            used = self.cvar.wait(used).unwrap_or_else(|e| e.into_inner());
        }
        *used += 1;
        drop(used);

        let existing = {
            let mut idle = self.idle.lock().unwrap_or_else(|e| e.into_inner());
            idle.pop()
        };
        let conn = match existing {
            Some(c) if !c.broken && c.tx_state == b'I' => c,
            _ => match PgConn::connect(&self.cfg) {
                Ok(c) => c,
                Err(e) => {
                    let mut used = self.in_use.lock().unwrap_or_else(|e| e.into_inner());
                    *used = used.saturating_sub(1);
                    self.cvar.notify_one();
                    return Err(e);
                }
            },
        };
        Ok(PooledConn {
            pool: self,
            conn: Some(conn),
        })
    }

    /// Borrows a pooled connection and starts a transaction (`BEGIN`), discarding stale idle
    /// sockets and retrying once on a fresh connection if the pooled socket was broken.
    pub fn begin(&self) -> Result<PooledConn<'_>, String> {
        let mut conn = self.get()?;
        match conn.query("BEGIN") {
            Ok(_) => Ok(conn),
            Err(_) if conn.is_broken() => {
                drop(conn);
                self.discard_idle();
                let mut fresh = self.get()?;
                fresh.query("BEGIN")?;
                Ok(fresh)
            }
            Err(e) => Err(e),
        }
    }

    /// Runs a single SQL query on a pooled connection (retrying once on a fresh socket if broken).
    pub fn query(&self, sql: &str) -> Result<PgResult, String> {
        let mut conn = self.get()?;
        match conn.query(sql) {
            Ok(res) => Ok(res),
            Err(_) if conn.is_broken() => {
                drop(conn);
                self.discard_idle();
                let mut fresh = self.get()?;
                fresh.query(sql)
            }
            Err(e) => Err(e),
        }
    }

    /// Runs a parameterized SQL query on a pooled connection.
    pub fn query_params(&self, sql: &str, params: &[Option<&str>]) -> Result<PgResult, String> {
        let mut conn = self.get()?;
        match conn.query_params(sql, params) {
            Ok(res) => Ok(res),
            Err(_) if conn.is_broken() => {
                drop(conn);
                self.discard_idle();
                let mut fresh = self.get()?;
                fresh.query_params(sql, params)
            }
            Err(e) => Err(e),
        }
    }

    /// Runs a single bounded Extended Query (`max_rows`) on a pooled connection.
    pub fn query_extended_bounded(
        &self,
        sql: &str,
        params: &[Option<&str>],
        max_rows: i32,
    ) -> Result<PgBoundedResult, String> {
        let mut conn = self.get()?;
        match conn.query_extended_bounded(sql, params, max_rows) {
            Ok(res) => Ok(res),
            Err(_) if conn.is_broken() => {
                drop(conn);
                self.discard_idle();
                let mut fresh = self.get()?;
                fresh.query_extended_bounded(sql, params, max_rows)
            }
            Err(e) => Err(e),
        }
    }
}

/// RAII handle returning a [`PgConn`] to its [`PgPool`] on drop.
pub struct PooledConn<'a> {
    pool: &'a PgPool,
    conn: Option<PgConn>,
}

impl PooledConn<'_> {
    /// Executes a SQL query on this leased connection.
    pub fn query(&mut self, sql: &str) -> Result<PgResult, String> {
        self.conn.as_mut().expect("active conn").query(sql)
    }

    /// Executes a parameterized SQL query on this leased connection.
    pub fn query_params(&mut self, sql: &str, params: &[Option<&str>]) -> Result<PgResult, String> {
        self.conn
            .as_mut()
            .expect("active conn")
            .query_params(sql, params)
    }

    /// Executes a bounded Extended Query (`max_rows`) on this leased connection.
    pub fn query_extended_bounded(
        &mut self,
        sql: &str,
        params: &[Option<&str>],
        max_rows: i32,
    ) -> Result<PgBoundedResult, String> {
        self.conn
            .as_mut()
            .expect("active conn")
            .query_extended_bounded(sql, params, max_rows)
    }

    /// Current PostgreSQL `ReadyForQuery` status byte (`b'I'`, `b'T'`, or `b'E'`).
    #[must_use]
    pub fn tx_state(&self) -> u8 {
        self.conn.as_ref().map_or(b'E', PgConn::tx_state)
    }

    /// Whether the underlying socket encountered an I/O error and will be discarded on drop.
    pub fn is_broken(&self) -> bool {
        self.conn.as_ref().is_none_or(|c| c.broken)
    }
}

impl Drop for PooledConn<'_> {
    fn drop(&mut self) {
        if let Some(mut conn) = self.conn.take()
            && conn.sanitize_before_return(self.pool.cfg.reset_session_on_return)
        {
            let mut idle = self.pool.idle.lock().unwrap_or_else(|e| e.into_inner());
            idle.push(conn);
        }
        let mut used = self.pool.in_use.lock().unwrap_or_else(|e| e.into_inner());
        *used = used.saturating_sub(1);
        self.pool.cvar.notify_one();
    }
}

fn read_frame(stream: &mut impl Read) -> io::Result<(u8, Vec<u8>)> {
    let mut hdr = [0u8; 5];
    stream.read_exact(&mut hdr)?;
    let tag = hdr[0];
    let len = i32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]);
    if len < 4 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid pgwire frame length",
        ));
    }
    let body_len = (len - 4) as usize;
    if body_len > MAX_PGWIRE_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "pgwire frame payload ({body_len} bytes) exceeds {MAX_PGWIRE_FRAME_BYTES} limit"
            ),
        ));
    }
    let mut body = vec![0u8; body_len];
    stream.read_exact(&mut body)?;
    Ok((tag, body))
}

fn write_frame_no_flush(stream: &mut impl Write, tag: u8, body: &[u8]) -> io::Result<()> {
    if body.len() > MAX_PGWIRE_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "pgwire frame payload ({} bytes) exceeds {MAX_PGWIRE_FRAME_BYTES} limit",
                body.len()
            ),
        ));
    }
    let len = i32::try_from(body.len() + 4)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "frame too large"))?;
    stream.write_all(&[tag])?;
    stream.write_all(&len.to_be_bytes())?;
    stream.write_all(body)
}

fn write_frame(stream: &mut impl Write, tag: u8, body: &[u8]) -> io::Result<()> {
    write_frame_no_flush(stream, tag, body)?;
    stream.flush()
}

fn parse_pg_error(body: &[u8]) -> String {
    let mut code = String::new();
    let mut msg = String::new();
    let mut i = 0;
    while i < body.len() && body[i] != 0 {
        let field = body[i];
        i += 1;
        let Some(rel) = body[i..].iter().position(|&b| b == 0) else {
            break;
        };
        let val = String::from_utf8_lossy(&body[i..i + rel]);
        if field == b'C' {
            code = val.into_owned();
        } else if field == b'M' {
            msg = val.into_owned();
        }
        i += rel + 1;
    }
    if code.is_empty() {
        msg
    } else {
        format!("{code}: {msg}")
    }
}

fn build_tls_client_config(ca_file: Option<&std::path::Path>) -> Result<Arc<ClientConfig>, String> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    if let Some(path) = ca_file {
        let pem = std::fs::read(path).map_err(|e| format!("read CA {}: {e}", path.display()))?;
        let mut roots = RootCertStore::empty();
        for cert in CertificateDer::pem_slice_iter(&pem) {
            let cert = cert.map_err(|e| format!("parse CA PEM: {e}"))?;
            roots.add(cert).map_err(|e| format!("add CA cert: {e}"))?;
        }
        let cfg = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| format!("TLS versions: {e}"))?
            .with_root_certificates(roots)
            .with_no_client_auth();
        return Ok(Arc::new(cfg));
    }
    // `sslmode=require` without a custom CA file encrypts transport without CA pinning,
    // matching libpq `sslmode=require`.
    #[derive(Debug)]
    struct AcceptAnyServerCert;
    impl rustls::client::danger::ServerCertVerifier for AcceptAnyServerCert {
        fn verify_server_cert(
            &self,
            _end_entity: &CertificateDer<'_>,
            _intermediates: &[CertificateDer<'_>],
            _server_name: &ServerName<'_>,
            _ocsp_response: &[u8],
            _now: rustls::pki_types::UnixTime,
        ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
            Ok(rustls::client::danger::ServerCertVerified::assertion())
        }
        fn verify_tls12_signature(
            &self,
            _message: &[u8],
            _cert: &CertificateDer<'_>,
            _dss: &rustls::DigitallySignedStruct,
        ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
            Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
        }
        fn verify_tls13_signature(
            &self,
            _message: &[u8],
            _cert: &CertificateDer<'_>,
            _dss: &rustls::DigitallySignedStruct,
        ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
            Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
        }
        fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
            rustls::crypto::ring::default_provider()
                .signature_verification_algorithms
                .supported_schemes()
        }
    }
    let cfg = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("TLS versions: {e}"))?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AcceptAnyServerCert))
        .with_no_client_auth();
    Ok(Arc::new(cfg))
}

fn make_client_nonce() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let hash = sha256(&nanos.to_be_bytes());
    b64_encode(&hash[..18])
}

fn scram_client_final(
    client_first_bare: &str,
    server_first: &str,
    password: &str,
    c_b64: &str,
) -> Result<(String, [u8; 32]), String> {
    let mut full_nonce = "";
    let mut salt_b64 = "";
    let mut iterations = 0u32;
    for attr in server_first.split(',') {
        if let Some(v) = attr.strip_prefix("r=") {
            full_nonce = v;
        } else if let Some(v) = attr.strip_prefix("s=") {
            salt_b64 = v;
        } else if let Some(v) = attr.strip_prefix("i=") {
            iterations = v
                .parse()
                .map_err(|_| "invalid SCRAM iteration count".to_owned())?;
        }
    }
    let salt = b64_decode(salt_b64).ok_or_else(|| "invalid SCRAM salt".to_owned())?;
    let mut sb = Vec::with_capacity(salt.len() + 4);
    sb.extend_from_slice(&salt);
    sb.extend_from_slice(&1u32.to_be_bytes());
    let mut u = hmac_sha256(password.as_bytes(), &sb);
    let mut salted = u;
    for _ in 1..iterations {
        u = hmac_sha256(password.as_bytes(), &u);
        for (dst, src) in salted.iter_mut().zip(u.iter()) {
            *dst ^= *src;
        }
    }
    let without_proof = format!("c={c_b64},r={full_nonce}");
    let auth_msg = format!("{client_first_bare},{server_first},{without_proof}");
    let client_key = hmac_sha256(&salted, b"Client Key");
    let stored_key = sha256(&client_key);
    let client_sig = hmac_sha256(&stored_key, auth_msg.as_bytes());
    let mut proof = [0u8; 32];
    for (p, (&ck, &cs)) in proof
        .iter_mut()
        .zip(client_key.iter().zip(client_sig.iter()))
    {
        *p = ck ^ cs;
    }
    let server_key = hmac_sha256(&salted, b"Server Key");
    let server_sig = hmac_sha256(&server_key, auth_msg.as_bytes());
    Ok((
        format!("{without_proof},p={}", b64_encode(&proof)),
        server_sig,
    ))
}

fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (data.len() as u64) * 8;
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[4 * i],
                chunk[4 * i + 1],
                chunk[4 * i + 2],
                chunk[4 * i + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (dst, src) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *dst = dst.wrapping_add(src);
        }
    }
    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[4 * i..4 * i + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    let mut block = [0u8; 64];
    if key.len() > 64 {
        let h = sha256(key);
        block[..32].copy_from_slice(&h);
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Vec::with_capacity(64 + msg.len());
    for b in block {
        inner.push(b ^ 0x36);
    }
    inner.extend_from_slice(msg);
    let inner_hash = sha256(&inner);
    let mut outer = [0u8; 96];
    for (i, b) in block.iter().enumerate() {
        outer[i] = b ^ 0x5c;
    }
    outer[64..96].copy_from_slice(&inner_hash);
    sha256(&outer)
}

fn b64_encode(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
        let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn b64_decode(s: &str) -> Option<Vec<u8>> {
    let bytes = s.as_bytes();
    if !bytes.len().is_multiple_of(4) {
        return None;
    }
    let val = |c: u8| -> Option<u32> {
        match c {
            b'A'..=b'Z' => Some(u32::from(c - b'A')),
            b'a'..=b'z' => Some(u32::from(c - b'a' + 26)),
            b'0'..=b'9' => Some(u32::from(c - b'0' + 52)),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    for chunk in bytes.as_chunks::<4>().0 {
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        out.push(((a << 2) | (b >> 4)) as u8);
        if chunk[2] != b'=' {
            let c = val(chunk[2])?;
            out.push((((b & 0x0f) << 4) | (c >> 2)) as u8);
            if chunk[3] != b'=' {
                let d = val(chunk[3])?;
                out.push((((c & 0x03) << 6) | d) as u8);
            }
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lazy_pool_reports_configured_max_conns() {
        let mut cfg = PgConfig::parse_url("postgres://rizzdb@127.0.0.1:5432/rizzdb").unwrap();
        cfg.pool_size = 6;
        let pool = PgPool::new_lazy(cfg);
        assert_eq!(pool.max_conns(), 6);
    }

    #[test]
    fn base64_roundtrip() {
        for sample in [&b""[..], b"a", b"ab", b"abc", b"rizzdb-pgwire"] {
            let encoded = b64_encode(sample);
            assert_eq!(b64_decode(&encoded).as_deref(), Some(sample));
        }
    }

    #[test]
    fn pgwire_frame_reader_and_writer_reject_oversized_and_short_frames() {
        // Length < 4 is malformed.
        let mut short_hdr = [b'D', 0, 0, 0, 3].as_slice();
        let err = read_frame(&mut short_hdr).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        // Payload of MAX_PGWIRE_FRAME_BYTES + 1 must fail before allocating or reading body.
        let too_big_len = i32::try_from(MAX_PGWIRE_FRAME_BYTES + 1 + 4).unwrap();
        let mut big_hdr = [0u8; 5];
        big_hdr[0] = b'D';
        big_hdr[1..5].copy_from_slice(&too_big_len.to_be_bytes());
        let mut slice = big_hdr.as_slice();
        let err = read_frame(&mut slice).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("exceeds"));

        // i32::MAX frame length must also fail cleanly without attempting a 2 GiB allocation.
        let mut max_hdr = [0u8; 5];
        max_hdr[0] = b'D';
        max_hdr[1..5].copy_from_slice(&i32::MAX.to_be_bytes());
        let mut slice = max_hdr.as_slice();
        let err = read_frame(&mut slice).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        // Outbound writer enforces the same MAX_PGWIRE_FRAME_BYTES ceiling.
        let oversized = vec![0u8; MAX_PGWIRE_FRAME_BYTES + 1];
        let mut sink = Vec::new();
        let err = write_frame_no_flush(&mut sink, b'Q', &oversized).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(sink.is_empty());
    }
}
