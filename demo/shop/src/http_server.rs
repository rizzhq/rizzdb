//! Zero-dependency, resource-bounded HTTP/1.1 keep-alive server for the RizzDB showcase app
//! (`demo/shop`; ADR-0041).
//!
//! Enforces strict per-connection and server-wide bounds:
//! - Bounded request-line, header-line, header-count, total-header, and request-body limits (never
//!   uses unbounded `BufRead::read_line`).
//! - Explicit `501 Not Implemented` rejection of `Transfer-Encoding` and `400 Bad Request` on
//!   conflicting duplicate `Content-Length` headers (eliminating request-smuggling shapes).
//! - Bounded concurrent connection count (`max_connections`) and fallible thread spawn
//!   (`std::thread::Builder::spawn`), returning `503 Service Unavailable` instead of panicking.
//! - Expiring keep-alive idle timeouts and bounded header/body read & write timeouts.

// HTTP socket deadlines run on real TCP sockets outside deterministic simulation (ADR-0011, ADR-0017).
#![allow(clippy::disallowed_methods)]

use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Resource limits and timeouts for [`HttpServer`].
#[derive(Clone, Debug)]
pub struct HttpServerConfig {
    /// Maximum allowed `Content-Length` body size in bytes (default: 4 MiB).
    pub max_body_bytes: usize,
    /// Maximum allowed request-line length in bytes including CRLF (default: 8 KiB).
    pub max_request_line_bytes: usize,
    /// Maximum allowed single header-line length in bytes including CRLF (default: 8 KiB).
    pub max_header_line_bytes: usize,
    /// Maximum allowed number of headers per request (default: 64).
    pub max_header_count: usize,
    /// Maximum allowed total header bytes per request (default: 32 KiB).
    pub max_header_bytes: usize,
    /// Maximum concurrent client connections (default: 64). Excess connections receive `503`.
    pub max_connections: usize,
    /// Maximum idle time between keep-alive requests before closing the socket (default: 30 s).
    pub keep_alive_timeout: Duration,
    /// Maximum time to finish reading one request's headers and body (default: 15 s).
    pub read_timeout: Duration,
    /// Socket write timeout for sending responses (default: 15 s).
    pub write_timeout: Duration,
}

impl Default for HttpServerConfig {
    fn default() -> Self {
        Self {
            max_body_bytes: 4 * 1024 * 1024,
            max_request_line_bytes: 8 * 1024,
            max_header_line_bytes: 8 * 1024,
            max_header_count: 64,
            max_header_bytes: 32 * 1024,
            max_connections: 64,
            keep_alive_timeout: Duration::from_secs(30),
            read_timeout: Duration::from_secs(15),
            write_timeout: Duration::from_secs(15),
        }
    }
}

/// Parsed HTTP/1.1 request passed to the [`HttpServer`] handler.
#[derive(Clone, Debug)]
pub struct HttpRequest {
    /// Uppercase HTTP method (e.g. `"GET"`, `"POST"`).
    pub method: String,
    /// Raw request target (path + optional `?query`).
    pub target: String,
    /// Path portion before `?`.
    pub path: String,
    /// Percent-decoded query parameters (`key=value`).
    pub query: HashMap<String, String>,
    /// Request headers in arrival order.
    pub headers: Vec<(String, String)>,
    /// Request body bytes (length bounded by [`HttpServerConfig::max_body_bytes`]).
    pub body: Vec<u8>,
}

impl HttpRequest {
    /// Returns the first header value whose name matches `name` ASCII case-insensitively.
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// HTTP/1.1 response returned by an [`HttpServer`] handler.
#[derive(Clone, Debug)]
pub struct HttpResponse {
    /// HTTP status code (e.g. `200`, `400`, `404`).
    pub status: u16,
    /// HTTP status reason phrase (e.g. `"OK"`, `"Bad Request"`).
    pub reason: &'static str,
    /// Value for the `Content-Type` header.
    pub content_type: &'static str,
    /// Response payload bytes.
    pub body: Vec<u8>,
    /// Optional additional response headers.
    pub extra_headers: Vec<(String, String)>,
}

impl HttpResponse {
    /// Builds a response with raw body bytes.
    #[must_use]
    pub fn new(
        status: u16,
        reason: &'static str,
        content_type: &'static str,
        body: Vec<u8>,
    ) -> Self {
        Self {
            status,
            reason,
            content_type,
            body,
            extra_headers: Vec::new(),
        }
    }

    /// Builds a UTF-8 text/HTML/JS/CSS response.
    #[must_use]
    pub fn text(
        status: u16,
        reason: &'static str,
        content_type: &'static str,
        body: impl Into<String>,
    ) -> Self {
        Self::new(status, reason, content_type, body.into().into_bytes())
    }

    /// Builds an `application/json` response from a serialized JSON string.
    #[must_use]
    pub fn json(status: u16, reason: &'static str, body: impl Into<String>) -> Self {
        Self::text(status, reason, "application/json", body)
    }

    /// Appends an extra header to the response.
    #[must_use]
    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.extra_headers.push((name.into(), value.into()));
        self
    }
}

/// Embedded bounded HTTP/1.1 keep-alive server.
pub struct HttpServer {
    addr: SocketAddr,
    shutdown: Arc<AtomicBool>,
    accept_thread: Option<JoinHandle<()>>,
}

impl HttpServer {
    /// Binds to `addr` (use `"127.0.0.1:0"` for an ephemeral port) and starts serving `handler`
    /// on a background accept thread with bounded connection concurrency.
    ///
    /// # Errors
    ///
    /// Propagates TCP bind, `local_addr`, `set_nonblocking`, or accept-thread spawn errors.
    // OS TCP listener & worker threads live outside deterministic simulation (ADR-0011).
    #[allow(clippy::disallowed_methods)]
    pub fn bind<F>(addr: &str, config: HttpServerConfig, handler: F) -> io::Result<Self>
    where
        F: Fn(&HttpRequest) -> HttpResponse + Send + Sync + 'static,
    {
        let listener = TcpListener::bind(addr)?;
        let local_addr = listener.local_addr()?;
        listener.set_nonblocking(true)?;
        let shutdown = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&shutdown);
        let handler = Arc::new(handler);
        let active = Arc::new(AtomicUsize::new(0));
        let max_conns = config.max_connections.max(1);

        let accept_thread = thread::Builder::new()
            .name("rizzdb-http-accept".to_owned())
            .spawn(move || {
                let mut workers: Vec<JoinHandle<()>> = Vec::new();
                while !stop.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_nodelay(true);
                            let _ = stream.set_nonblocking(false);
                            if !try_acquire_slot(&active, max_conns) {
                                reject_busy(&mut stream);
                                continue;
                            }
                            let guard = ConnGuard(Arc::clone(&active));
                            let h = Arc::clone(&handler);
                            let st_stop = Arc::clone(&stop);
                            let cfg = config.clone();
                            match thread::Builder::new()
                                .name("rizzdb-http-conn".to_owned())
                                .spawn(move || {
                                    // Drop `_guard` (releasing the concurrency slot) before
                                    // dropping `stream` (sending TCP FIN) so a peer that observes
                                    // EOF and immediately reconnects is guaranteed to see the
                                    // freed slot.
                                    let stream = stream;
                                    let _guard = guard;
                                    handle_connection(&stream, &cfg, h.as_ref(), &st_stop);
                                }) {
                                Ok(w) => workers.push(w),
                                Err(_) => {
                                    // `guard` was moved into the closure and dropped on spawn failure.
                                    // We cannot touch `stream` because it was also moved; closing it
                                    // cleanly releases the client without panicking on EAGAIN.
                                }
                            }
                        }
                        Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(2));
                        }
                        Err(_) => break,
                    }
                    workers.retain(|w| !w.is_finished());
                }
                for w in workers {
                    let _ = w.join();
                }
            })?;

        Ok(Self {
            addr: local_addr,
            shutdown,
            accept_thread: Some(accept_thread),
        })
    }

    /// Actual bound socket address.
    #[must_use]
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// Signals shutdown and joins the accept thread and all active connection workers.
    pub fn shutdown(mut self) {
        self.shutdown.store(true, Ordering::Release);
        if let Some(h) = self.accept_thread.take() {
            let _ = h.join();
        }
    }
}

impl Drop for HttpServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        if let Some(h) = self.accept_thread.take() {
            let _ = h.join();
        }
    }
}

struct ConnGuard(Arc<AtomicUsize>);

impl Drop for ConnGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

fn try_acquire_slot(active: &AtomicUsize, max_conns: usize) -> bool {
    let mut cur = active.load(Ordering::Acquire);
    while cur < max_conns {
        match active.compare_exchange_weak(cur, cur + 1, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return true,
            Err(next) => cur = next,
        }
    }
    false
}

fn reject_busy(stream: &mut TcpStream) {
    let _ = stream.set_write_timeout(Some(Duration::from_secs(1)));
    let resp = HttpResponse::json(
        503,
        "Service Unavailable",
        r#"{"error":"too many concurrent HTTP connections"}"#,
    );
    let _ = write_response(stream, &resp, true);
}

enum LineError {
    Eof,
    TooLong,
    TimedOut,
    Io,
}

/// Reads a single LF-terminated line up to `max_bytes` using buffered slices — never allocates
/// unbounded memory even if a peer sends megabytes without a newline.
fn read_bounded_line<R: Read>(
    reader: &mut BufReader<R>,
    out: &mut Vec<u8>,
    max_bytes: usize,
    deadline: Instant,
    stop: &AtomicBool,
) -> Result<(), LineError> {
    out.clear();
    loop {
        if stop.load(Ordering::Acquire) {
            return Err(LineError::Eof);
        }
        let buf = match reader.fill_buf() {
            Ok([]) => {
                return if out.is_empty() {
                    Err(LineError::Eof)
                } else {
                    Err(LineError::Io)
                };
            }
            Ok(b) => b,
            Err(ref e)
                if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut =>
            {
                if Instant::now() >= deadline {
                    return Err(LineError::TimedOut);
                }
                continue;
            }
            Err(_) => return Err(LineError::Io),
        };

        let nl_pos = buf.iter().position(|&b| b == b'\n');
        let take = nl_pos.map_or(buf.len(), |p| p + 1);
        if out.len().saturating_add(take) > max_bytes {
            return Err(LineError::TooLong);
        }
        out.extend_from_slice(&buf[..take]);
        reader.consume(take);
        if nl_pos.is_some() {
            return Ok(());
        }
    }
}

fn read_exact_with_deadline<R: Read>(
    reader: &mut BufReader<R>,
    buf: &mut [u8],
    deadline: Instant,
    stop: &AtomicBool,
) -> Result<(), LineError> {
    let mut read = 0usize;
    while read < buf.len() {
        if stop.load(Ordering::Acquire) {
            return Err(LineError::Eof);
        }
        match reader.read(&mut buf[read..]) {
            Ok(0) => return Err(LineError::Eof),
            Ok(n) => read += n,
            Err(ref e)
                if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut =>
            {
                if Instant::now() >= deadline {
                    return Err(LineError::TimedOut);
                }
            }
            Err(_) => return Err(LineError::Io),
        }
    }
    Ok(())
}

fn send_error_and_close<W: Write>(writer: &mut W, status: u16, reason: &'static str, msg: &str) {
    let escaped = msg.replace('\\', "\\\\").replace('"', "\\\"");
    let resp = HttpResponse::json(status, reason, format!(r#"{{"error":"{escaped}"}}"#));
    let _ = write_response(writer, &resp, true);
}

#[allow(clippy::disallowed_methods)] // OS socket timeouts & wall-clock deadlines (ADR-0011)
fn handle_connection<F>(
    mut stream: &TcpStream,
    config: &HttpServerConfig,
    handler: &F,
    stop: &AtomicBool,
) where
    F: Fn(&HttpRequest) -> HttpResponse,
{
    let poll_tick = config
        .keep_alive_timeout
        .min(config.read_timeout)
        .clamp(Duration::from_millis(20), Duration::from_millis(250));
    let _ = stream.set_read_timeout(Some(poll_tick));
    let _ = stream.set_write_timeout(Some(config.write_timeout));
    let reader = BufReader::with_capacity(16 * 1024, stream);
    serve_stream(reader, &mut stream, config, handler, stop);
}

#[allow(clippy::disallowed_methods)]
fn serve_stream<R: Read, W: Write, F>(
    mut reader: BufReader<R>,
    writer: &mut W,
    config: &HttpServerConfig,
    handler: &F,
    stop: &AtomicBool,
) where
    F: Fn(&HttpRequest) -> HttpResponse,
{
    let mut line_buf: Vec<u8> = Vec::with_capacity(512);

    while !stop.load(Ordering::Acquire) {
        let idle_deadline = Instant::now() + config.keep_alive_timeout;
        match read_bounded_line(
            &mut reader,
            &mut line_buf,
            config.max_request_line_bytes,
            idle_deadline,
            stop,
        ) {
            Ok(()) => {}
            Err(LineError::TooLong) => {
                send_error_and_close(writer, 414, "URI Too Long", "request line exceeds cap");
                break;
            }
            Err(LineError::Eof | LineError::TimedOut | LineError::Io) => break,
        }

        let Ok(req_line_str) = std::str::from_utf8(&line_buf) else {
            send_error_and_close(writer, 400, "Bad Request", "non-UTF-8 request line");
            break;
        };
        let req_line = req_line_str.trim_end_matches(['\r', '\n']);
        if req_line.is_empty() {
            continue;
        }
        let mut parts = req_line.split_whitespace();
        let (Some(method), Some(target)) = (parts.next(), parts.next()) else {
            send_error_and_close(writer, 400, "Bad Request", "malformed request line");
            break;
        };
        let version = parts.next().unwrap_or("HTTP/1.1");
        if parts.next().is_some()
            || !(version.eq_ignore_ascii_case("HTTP/1.1")
                || version.eq_ignore_ascii_case("HTTP/1.0"))
        {
            send_error_and_close(writer, 400, "Bad Request", "unsupported HTTP version");
            break;
        }
        let method = method.to_owned();
        let target = target.to_owned();
        let mut close_conn = version.eq_ignore_ascii_case("HTTP/1.0");

        let req_deadline = Instant::now() + config.read_timeout;
        let mut headers: Vec<(String, String)> = Vec::new();
        let mut total_header_bytes = 0usize;
        let mut content_len: Option<usize> = None;
        let mut proto_error: Option<(u16, &'static str, &'static str)> = None;

        loop {
            match read_bounded_line(
                &mut reader,
                &mut line_buf,
                config.max_header_line_bytes,
                req_deadline,
                stop,
            ) {
                Ok(()) => {}
                Err(LineError::TooLong) => {
                    proto_error = Some((
                        431,
                        "Request Header Fields Too Large",
                        "header line exceeds cap",
                    ));
                    break;
                }
                Err(LineError::TimedOut) => {
                    proto_error = Some((408, "Request Timeout", "timed out reading headers"));
                    break;
                }
                Err(LineError::Eof | LineError::Io) => return,
            }

            total_header_bytes = total_header_bytes.saturating_add(line_buf.len());
            if total_header_bytes > config.max_header_bytes {
                proto_error = Some((
                    431,
                    "Request Header Fields Too Large",
                    "total headers exceed cap",
                ));
                break;
            }
            let Ok(hdr_str) = std::str::from_utf8(&line_buf) else {
                proto_error = Some((400, "Bad Request", "non-UTF-8 header"));
                break;
            };
            let hdr = hdr_str.trim_end_matches(['\r', '\n']);
            if hdr.is_empty() {
                break;
            }
            if headers.len() >= config.max_header_count {
                proto_error = Some((
                    431,
                    "Request Header Fields Too Large",
                    "header count exceeds cap",
                ));
                break;
            }
            let Some((raw_k, raw_v)) = hdr.split_once(':') else {
                proto_error = Some((400, "Bad Request", "malformed header line"));
                break;
            };
            let k = raw_k.trim();
            let v = raw_v.trim();
            if k.is_empty() {
                proto_error = Some((400, "Bad Request", "empty header name"));
                break;
            }
            if k.eq_ignore_ascii_case("transfer-encoding") {
                proto_error = Some((501, "Not Implemented", "Transfer-Encoding is not supported"));
                break;
            }
            if k.eq_ignore_ascii_case("content-length") {
                match v.parse::<usize>() {
                    Ok(n) if n > config.max_body_bytes => {
                        proto_error = Some((
                            413,
                            "Payload Too Large",
                            "request body exceeds configured limit",
                        ));
                        break;
                    }
                    Ok(n) => {
                        if let Some(prev) = content_len
                            && prev != n
                        {
                            proto_error = Some((
                                400,
                                "Bad Request",
                                "conflicting duplicate Content-Length headers",
                            ));
                            break;
                        }
                        content_len = Some(n);
                    }
                    Err(_) => {
                        proto_error = Some((400, "Bad Request", "invalid Content-Length header"));
                        break;
                    }
                }
            } else if k.eq_ignore_ascii_case("connection") {
                if v.eq_ignore_ascii_case("close") {
                    close_conn = true;
                } else if v.eq_ignore_ascii_case("keep-alive") {
                    close_conn = false;
                }
            }
            headers.push((k.to_owned(), v.to_owned()));
        }

        if let Some((status, reason, msg)) = proto_error {
            send_error_and_close(writer, status, reason, msg);
            break;
        }

        let body_len = content_len.unwrap_or(0);
        let mut body = vec![0u8; body_len];
        if body_len > 0 {
            match read_exact_with_deadline(&mut reader, &mut body, req_deadline, stop) {
                Ok(()) => {}
                Err(LineError::TimedOut) => {
                    send_error_and_close(
                        writer,
                        408,
                        "Request Timeout",
                        "timed out reading request body",
                    );
                    break;
                }
                Err(_) => break,
            }
        }

        let (raw_path, query) = match target.split_once('?') {
            Some((p, qs)) => (p.to_owned(), parse_query_string(qs)),
            None => (target.clone(), HashMap::new()),
        };
        let req = HttpRequest {
            method,
            target,
            path: raw_path,
            query,
            headers,
            body,
        };
        let resp = handler(&req);
        if write_response(writer, &resp, close_conn).is_err() {
            break;
        }
        if close_conn {
            break;
        }
    }
}

/// Baseline HTTP/1.1 & HTTP/1.0 request seeds covering pipelined keep-alive requests, percent-encoded
/// query strings, JSON bodies, chunked `Transfer-Encoding` rejection (`501`), and conflicting
/// duplicate `Content-Length` rejection (`400`).
#[doc(hidden)]
pub fn seed_corpus_http() -> Vec<(&'static str, Vec<u8>)> {
    vec![
        (
            "keepalive_pipeline",
            b"GET /api/items?cat=books+ai&tag=%2Fusb%2Dc HTTP/1.1\r\nHost: localhost\r\nConnection: keep-alive\r\n\r\nPOST /api/orders?dry=1 HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 14\r\nConnection: close\r\n\r\n{\"qty\":3,\"ok\":1}".to_vec(),
        ),
        (
            "http10_get",
            b"GET /healthz?probe=true&empty HTTP/1.0\r\nUser-Agent: rizz-fuzz\r\n\r\n".to_vec(),
        ),
        (
            "smuggling_chunked_501",
            b"POST /ingest HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\nContent-Length: 5\r\n\r\n0\r\n\r\n".to_vec(),
        ),
        (
            "duplicate_cl_400",
            b"POST /ingest HTTP/1.1\r\nContent-Length: 4\r\nContent-Length: 8\r\n\r\ntest".to_vec(),
        ),
    ]
}

/// Deterministic in-memory fuzz harness exercising keep-alive HTTP/1.1 & HTTP/1.0 request framing,
/// header/body caps, smuggling guards, query percent-decoding, and response serialization.
#[doc(hidden)]
pub fn fuzz_http_bytes(data: &[u8]) -> Vec<u8> {
    let config = HttpServerConfig {
        max_body_bytes: 4096,
        max_request_line_bytes: 512,
        max_header_line_bytes: 512,
        max_header_count: 16,
        max_header_bytes: 4096,
        max_connections: 4,
        keep_alive_timeout: Duration::from_secs(1),
        read_timeout: Duration::from_secs(1),
        write_timeout: Duration::from_secs(1),
    };
    let stop = AtomicBool::new(false);
    let reader = BufReader::with_capacity(256, io::Cursor::new(data));
    let mut out = Vec::new();
    serve_stream(
        reader,
        &mut out,
        &config,
        &|req| {
            let host = req.header("host").unwrap_or("");
            HttpResponse::json(
                200,
                "OK",
                format!(
                    r#"{{"m":"{}","n":{},"q":{},"h":{}}}"#,
                    req.method,
                    req.body.len(),
                    req.query.len(),
                    host.len()
                ),
            )
            .with_header("X-Fuzz", "1")
        },
        &stop,
    );
    out
}

const DEFAULT_SECURITY_HEADERS: [(&str, &str); 3] = [
    ("X-Content-Type-Options", "nosniff"),
    ("X-Frame-Options", "DENY"),
    ("Referrer-Policy", "no-referrer"),
];

fn contains_header_ctrl(s: &str) -> bool {
    s.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0)
}

fn write_response<W: Write>(w: &mut W, resp: &HttpResponse, close: bool) -> io::Result<()> {
    if contains_header_ctrl(resp.reason) || contains_header_ctrl(resp.content_type) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "response status/content-type contains forbidden control character",
        ));
    }
    for (k, v) in &resp.extra_headers {
        if k.is_empty() || contains_header_ctrl(k) || contains_header_ctrl(v) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "response header contains forbidden control character",
            ));
        }
    }
    let conn = if close { "close" } else { "keep-alive" };
    let mut header = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: {conn}\r\n",
        resp.status,
        resp.reason,
        resp.content_type,
        resp.body.len(),
    );
    for (sec_k, sec_v) in DEFAULT_SECURITY_HEADERS {
        if !resp
            .extra_headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case(sec_k))
        {
            header.push_str(sec_k);
            header.push_str(": ");
            header.push_str(sec_v);
            header.push_str("\r\n");
        }
    }
    for (k, v) in &resp.extra_headers {
        header.push_str(k);
        header.push_str(": ");
        header.push_str(v);
        header.push_str("\r\n");
    }
    header.push_str("\r\n");
    let mut frame = Vec::with_capacity(header.len() + resp.body.len());
    frame.extend_from_slice(header.as_bytes());
    frame.extend_from_slice(&resp.body);
    w.write_all(&frame)?;
    w.flush()
}

/// Parses an `application/x-www-form-urlencoded` query string (without the leading `?`) into a
/// map of percent-decoded key/value pairs.
#[must_use]
pub fn parse_query_string(raw: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for pair in raw.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        out.insert(percent_decode(k), percent_decode(v));
    }
    out
}

/// Decodes `%XX` hex escapes and `+` spaces in URL query components.
#[must_use]
pub fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let (Some(h), Some(l)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                    out.push((h << 4) | l);
                    i += 3;
                } else {
                    out.push(b'%');
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::disallowed_methods)]
mod tests {
    use super::*;

    fn raw_exchange(addr: SocketAddr, req: &[u8]) -> String {
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        s.write_all(req).unwrap();
        s.flush().unwrap();
        let mut buf = Vec::new();
        let _ = s.read_to_end(&mut buf);
        String::from_utf8_lossy(&buf).into_owned()
    }

    #[test]
    fn malformed_and_oversized_http_requests_are_rejected_without_oom_or_smuggling() {
        let cfg = HttpServerConfig {
            max_body_bytes: 64,
            max_request_line_bytes: 64,
            max_header_line_bytes: 64,
            max_header_count: 4,
            max_header_bytes: 160,
            max_connections: 8,
            keep_alive_timeout: Duration::from_secs(2),
            read_timeout: Duration::from_secs(2),
            write_timeout: Duration::from_secs(2),
        };
        let srv = HttpServer::bind("127.0.0.1:0", cfg, |req| {
            HttpResponse::json(
                200,
                "OK",
                format!(
                    r#"{{"path":"{}","q":"{}","len":{}}}"#,
                    req.path,
                    req.query.get("k").map_or("", String::as_str),
                    req.body.len()
                ),
            )
        })
        .unwrap();
        let addr = srv.local_addr();

        // 1. Oversized request line (no newline within cap) -> 414 URI Too Long.
        let huge_path = "a".repeat(200);
        let resp = raw_exchange(
            addr,
            format!("GET /{huge_path} HTTP/1.1\r\n\r\n").as_bytes(),
        );
        assert!(resp.starts_with("HTTP/1.1 414 "), "got: {resp}");

        // 2. Oversized header line -> 431 Request Header Fields Too Large.
        let huge_hdr = "x".repeat(120);
        let resp = raw_exchange(
            addr,
            format!("GET / HTTP/1.1\r\nX-Big: {huge_hdr}\r\n\r\n").as_bytes(),
        );
        assert!(resp.starts_with("HTTP/1.1 431 "), "got: {resp}");

        // 3. Too many headers -> 431.
        let resp = raw_exchange(
            addr,
            b"GET / HTTP/1.1\r\nA: 1\r\nB: 2\r\nC: 3\r\nD: 4\r\nE: 5\r\n\r\n",
        );
        assert!(resp.starts_with("HTTP/1.1 431 "), "got: {resp}");

        // 4. Transfer-Encoding: chunked -> 501 Not Implemented (no request smuggling).
        let resp = raw_exchange(
            addr,
            b"POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\nContent-Length: 4\r\n\r\n0\r\n\r\n",
        );
        assert!(resp.starts_with("HTTP/1.1 501 "), "got: {resp}");

        // 5. Conflicting duplicate Content-Length -> 400 Bad Request.
        let resp = raw_exchange(
            addr,
            b"POST / HTTP/1.1\r\nContent-Length: 2\r\nContent-Length: 5\r\n\r\nhi",
        );
        assert!(resp.starts_with("HTTP/1.1 400 "), "got: {resp}");

        // 6. Body exceeding max_body_bytes -> 413 Payload Too Large.
        let resp = raw_exchange(addr, b"POST / HTTP/1.1\r\nContent-Length: 100\r\n\r\n");
        assert!(resp.starts_with("HTTP/1.1 413 "), "got: {resp}");

        // 7. Valid keep-alive request with percent-encoded query string works cleanly.
        let resp = raw_exchange(
            addr,
            b"POST /hi?k=a+b%20c HTTP/1.1\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello",
        );
        assert!(resp.starts_with("HTTP/1.1 200 OK"), "got: {resp}");
        assert!(resp.contains(r#""path":"/hi""#), "got: {resp}");
        assert!(resp.contains(r#""q":"a b c""#), "got: {resp}");
        assert!(resp.contains(r#""len":5"#), "got: {resp}");

        srv.shutdown();
    }

    #[test]
    fn keep_alive_timeout_closes_idle_socket_and_connection_cap_returns_503() {
        let cfg = HttpServerConfig {
            max_connections: 1,
            keep_alive_timeout: Duration::from_millis(120),
            read_timeout: Duration::from_secs(2),
            write_timeout: Duration::from_secs(2),
            ..HttpServerConfig::default()
        };
        let srv = HttpServer::bind("127.0.0.1:0", cfg, |_| {
            HttpResponse::json(200, "OK", r#"{"ok":true}"#)
        })
        .unwrap();
        let addr = srv.local_addr();

        // Occupy the single connection slot with a keep-alive client.
        let mut s1 = TcpStream::connect(addr).unwrap();
        s1.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        s1.write_all(b"GET /a HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        let mut buf = [0u8; 256];
        let n = s1.read(&mut buf).unwrap();
        assert!(
            std::str::from_utf8(&buf[..n])
                .unwrap()
                .starts_with("HTTP/1.1 200 OK")
        );

        // Second concurrent connection immediately hits max_connections -> 503 without panicking.
        let resp2 = raw_exchange(addr, b"GET /b HTTP/1.1\r\nConnection: close\r\n\r\n");
        assert!(resp2.starts_with("HTTP/1.1 503 "), "got: {resp2}");

        // Waiting past keep_alive_timeout closes s1 (EOF on read).
        let n2 = s1.read(&mut buf).unwrap();
        assert_eq!(n2, 0, "idle keep-alive connection must close on timeout");

        // After s1 closes, the slot is free and a new request succeeds.
        let resp3 = raw_exchange(addr, b"GET /c HTTP/1.1\r\nConnection: close\r\n\r\n");
        assert!(resp3.starts_with("HTTP/1.1 200 OK"), "got: {resp3}");

        srv.shutdown();
    }

    #[test]
    fn security_headers_are_emitted_on_responses_and_respect_overrides() {
        let mut out = Vec::new();
        let resp = HttpResponse::json(200, "OK", r#"{"ok":true}"#);
        write_response(&mut out, &resp, true).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("X-Content-Type-Options: nosniff\r\n"),
            "missing nosniff: {text}"
        );
        assert!(
            text.contains("X-Frame-Options: DENY\r\n"),
            "missing X-Frame-Options: {text}"
        );
        assert!(
            text.contains("Referrer-Policy: no-referrer\r\n"),
            "missing Referrer-Policy: {text}"
        );

        let mut overridden = Vec::new();
        let resp2 = HttpResponse::json(200, "OK", r#"{"ok":true}"#)
            .with_header("x-frame-options", "SAMEORIGIN");
        write_response(&mut overridden, &resp2, true).unwrap();
        let text2 = String::from_utf8(overridden).unwrap();
        assert!(
            text2.contains("x-frame-options: SAMEORIGIN\r\n"),
            "missing override: {text2}"
        );
        assert!(
            !text2.contains("X-Frame-Options: DENY\r\n"),
            "duplicate X-Frame-Options header emitted: {text2}"
        );

        // CR/LF/NUL control characters in extra_headers must be rejected (no response splitting).
        let mut crlf_out = Vec::new();
        let bad_resp = HttpResponse::json(200, "OK", r#"{"ok":true}"#)
            .with_header("X-Test", "ok\r\nSet-Cookie: pwn=1");
        let err = write_response(&mut crlf_out, &bad_resp, true).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(crlf_out.is_empty());
    }
}
