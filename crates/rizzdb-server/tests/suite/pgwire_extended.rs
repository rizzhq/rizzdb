//! End-to-end integration tests for PostgreSQL v3.0 Extended Query Protocol (`Parse`/`Bind`/
//! `Describe`/`Execute`/`Close`/`Flush`/`Sync`), binary & text codecs, error recovery &
//! `ReadyForQuery('E')`, password auth, real `rustls` TLS negotiation + `require_tls`,
//! connection & idle-in-transaction timeouts (with MVCC pin release verification), online
//! `BACKUP TO`, and the HTTP `/metrics` endpoint.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
#[cfg(feature = "tls")]
use std::process::Command;
#[cfg(feature = "tls")]
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use rizzdb::{Database, DatabaseConfig};
#[cfg(feature = "tls")]
use rizzdb_server::{AuthConfig, TlsConfig};
use rizzdb_server::{Server, ServerConfig};
#[cfg(feature = "tls")]
use rustls::pki_types::{CertificateDer, ServerName, pem::PemObject};
#[cfg(feature = "tls")]
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};

enum TestStream {
    Plain(TcpStream),
    #[cfg(feature = "tls")]
    Tls(Box<StreamOwned<ClientConnection, TcpStream>>),
}

impl Read for TestStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Plain(s) => s.read(buf),
            #[cfg(feature = "tls")]
            Self::Tls(s) => s.read(buf),
        }
    }
}

impl Write for TestStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Self::Plain(s) => s.write(buf),
            #[cfg(feature = "tls")]
            Self::Tls(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::Plain(s) => s.flush(),
            #[cfg(feature = "tls")]
            Self::Tls(s) => s.flush(),
        }
    }
}

#[derive(Debug)]
struct WireMsg {
    tag: u8,
    body: Vec<u8>,
}

struct ExtClient {
    stream: TestStream,
}

impl ExtClient {
    fn connect_plain(addr: SocketAddr, user: &str, password: Option<&str>) -> Result<Self, String> {
        let tcp = TcpStream::connect(addr).expect("connect");
        tcp.set_read_timeout(Some(Duration::from_secs(5)))
            .expect("ok");
        let mut client = Self {
            stream: TestStream::Plain(tcp),
        };
        client.startup(user, password)?;
        Ok(client)
    }

    #[cfg(feature = "tls")]
    fn connect_tls(
        addr: SocketAddr,
        ca_cert_pem: &[u8],
        user: &str,
        password: Option<&str>,
    ) -> Result<Self, String> {
        let mut tcp = TcpStream::connect(addr).expect("connect");
        tcp.set_read_timeout(Some(Duration::from_secs(5)))
            .expect("ok");

        // Send PostgreSQL SSLRequest.
        let mut req = Vec::with_capacity(8);
        req.extend_from_slice(&8_i32.to_be_bytes());
        req.extend_from_slice(&80_877_103_i32.to_be_bytes());
        tcp.write_all(&req).expect("ok");
        tcp.flush().expect("ok");

        let mut reply = [0u8; 1];
        tcp.read_exact(&mut reply).expect("ok");
        if reply[0] != b'S' {
            return Err(format!("server declined TLS with {:?}", reply[0] as char));
        }

        let mut roots = RootCertStore::empty();
        for cert in CertificateDer::pem_slice_iter(ca_cert_pem) {
            roots.add(cert.expect("valid cert")).expect("add root");
        }
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let tls_cfg = Arc::new(
            ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .expect("ok")
                .with_root_certificates(roots)
                .with_no_client_auth(),
        );
        let server_name = ServerName::try_from("localhost".to_owned()).expect("ok");
        let conn = ClientConnection::new(tls_cfg, server_name).expect("ok");
        let mut tls = StreamOwned::new(conn, tcp);
        while tls.conn.is_handshaking() {
            tls.conn.complete_io(&mut tls.sock).expect("TLS handshake");
        }
        let mut client = Self {
            stream: TestStream::Tls(Box::new(tls)),
        };
        client.startup(user, password)?;
        Ok(client)
    }

    fn startup(&mut self, user: &str, password: Option<&str>) -> Result<(), String> {
        let mut payload = Vec::new();
        payload.extend_from_slice(&196_608_i32.to_be_bytes());
        payload.extend_from_slice(b"user\0");
        payload.extend_from_slice(user.as_bytes());
        payload.push(0);
        payload.extend_from_slice(b"database\0rizzdb\0\0");
        let len = (payload.len() + 4) as i32;
        self.stream.write_all(&len.to_be_bytes()).expect("ok");
        self.stream.write_all(&payload).expect("ok");
        self.stream.flush().expect("ok");

        loop {
            let msg = self.read_msg().map_err(|e| e.to_string())?;
            match msg.tag {
                b'R' => {
                    let code = i32::from_be_bytes(msg.body[0..4].try_into().expect("ok"));
                    if code == 3 {
                        let pw = password.unwrap_or("");
                        let mut pw_body = pw.as_bytes().to_vec();
                        pw_body.push(0);
                        self.send_msg(b'p', &pw_body);
                        self.stream.flush().expect("ok");
                    }
                }
                b'E' => return Err(parse_error_code_and_msg(&msg.body)),
                b'Z' => return Ok(()),
                _ => {}
            }
        }
    }

    fn send_msg(&mut self, tag: u8, body: &[u8]) {
        let len = (body.len() + 4) as i32;
        self.stream.write_all(&[tag]).expect("ok");
        self.stream.write_all(&len.to_be_bytes()).expect("ok");
        self.stream.write_all(body).expect("ok");
    }

    fn flush(&mut self) {
        self.stream.flush().expect("ok");
    }

    fn read_msg(&mut self) -> std::io::Result<WireMsg> {
        let mut hdr = [0u8; 5];
        self.stream.read_exact(&mut hdr)?;
        let tag = hdr[0];
        let len = i32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
        let mut body = vec![0u8; len - 4];
        self.stream.read_exact(&mut body)?;
        Ok(WireMsg { tag, body })
    }

    fn read_until_ready(&mut self) -> (Vec<WireMsg>, u8) {
        let mut out = Vec::new();
        loop {
            let msg = self.read_msg().expect("read message");
            if msg.tag == b'Z' {
                let status = msg.body[0];
                return (out, status);
            }
            out.push(msg);
        }
    }

    fn simple_query(&mut self, sql: &str) -> (Vec<WireMsg>, u8) {
        let mut body = sql.as_bytes().to_vec();
        body.push(0);
        self.send_msg(b'Q', &body);
        self.flush();
        self.read_until_ready()
    }

    fn send_parse(&mut self, name: &str, sql: &str, oids: &[i32]) {
        let mut body = Vec::new();
        body.extend_from_slice(name.as_bytes());
        body.push(0);
        body.extend_from_slice(sql.as_bytes());
        body.push(0);
        body.extend_from_slice(&(oids.len() as i16).to_be_bytes());
        for &oid in oids {
            body.extend_from_slice(&oid.to_be_bytes());
        }
        self.send_msg(b'P', &body);
    }

    fn send_bind(
        &mut self,
        portal: &str,
        stmt: &str,
        param_fmts: &[i16],
        params: &[Option<&[u8]>],
        result_fmts: &[i16],
    ) {
        let mut body = Vec::new();
        body.extend_from_slice(portal.as_bytes());
        body.push(0);
        body.extend_from_slice(stmt.as_bytes());
        body.push(0);
        body.extend_from_slice(&(param_fmts.len() as i16).to_be_bytes());
        for &f in param_fmts {
            body.extend_from_slice(&f.to_be_bytes());
        }
        body.extend_from_slice(&(params.len() as i16).to_be_bytes());
        for p in params {
            match p {
                None => body.extend_from_slice(&(-1_i32).to_be_bytes()),
                Some(bytes) => {
                    body.extend_from_slice(&(bytes.len() as i32).to_be_bytes());
                    body.extend_from_slice(bytes);
                }
            }
        }
        body.extend_from_slice(&(result_fmts.len() as i16).to_be_bytes());
        for &f in result_fmts {
            body.extend_from_slice(&f.to_be_bytes());
        }
        self.send_msg(b'B', &body);
    }

    fn send_describe(&mut self, kind: u8, name: &str) {
        let mut body = vec![kind];
        body.extend_from_slice(name.as_bytes());
        body.push(0);
        self.send_msg(b'D', &body);
    }

    fn send_execute(&mut self, portal: &str, max_rows: i32) {
        let mut body = portal.as_bytes().to_vec();
        body.push(0);
        body.extend_from_slice(&max_rows.to_be_bytes());
        self.send_msg(b'E', &body);
    }

    fn send_close(&mut self, kind: u8, name: &str) {
        let mut body = vec![kind];
        body.extend_from_slice(name.as_bytes());
        body.push(0);
        self.send_msg(b'C', &body);
    }

    fn send_sync(&mut self) {
        self.send_msg(b'S', &[]);
        self.flush();
    }

    fn terminate(mut self) {
        self.send_msg(b'X', &[]);
        self.flush();
    }
}

fn parse_error_code_and_msg(body: &[u8]) -> String {
    let mut i = 0;
    let mut code = String::new();
    let mut msg = String::new();
    while i < body.len() && body[i] != 0 {
        let kind = body[i];
        i += 1;
        let end = body[i..].iter().position(|&b| b == 0).expect("ok");
        let val = String::from_utf8_lossy(&body[i..i + end]).into_owned();
        i += end + 1;
        if kind == b'C' {
            code = val;
        } else if kind == b'M' {
            msg = val;
        }
    }
    format!("{code}: {msg}")
}

fn parse_data_row(body: &[u8]) -> Vec<Option<Vec<u8>>> {
    let n = i16::from_be_bytes([body[0], body[1]]) as usize;
    let mut off = 2;
    let mut cells = Vec::with_capacity(n);
    for _ in 0..n {
        let len = i32::from_be_bytes(body[off..off + 4].try_into().expect("ok"));
        off += 4;
        if len < 0 {
            cells.push(None);
        } else {
            let len = len as usize;
            cells.push(Some(body[off..off + len].to_vec()));
            off += len;
        }
    }
    cells
}

fn parse_row_desc(body: &[u8]) -> Vec<(String, i32, i16)> {
    let n = i16::from_be_bytes([body[0], body[1]]) as usize;
    let mut off = 2;
    let mut cols = Vec::with_capacity(n);
    for _ in 0..n {
        let end = body[off..].iter().position(|&b| b == 0).expect("ok");
        let name = String::from_utf8_lossy(&body[off..off + end]).into_owned();
        off += end + 1;
        off += 6; // table OID (4) + col attr (2)
        let oid = i32::from_be_bytes(body[off..off + 4].try_into().expect("ok"));
        off += 4;
        off += 6; // type size (2) + type mod (4)
        let fmt = i16::from_be_bytes(body[off..off + 2].try_into().expect("ok"));
        off += 2;
        cols.push((name, oid, fmt));
    }
    cols
}

fn parse_param_desc(body: &[u8]) -> Vec<i32> {
    let n = i16::from_be_bytes([body[0], body[1]]) as usize;
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let off = 2 + i * 4;
        out.push(i32::from_be_bytes(
            body[off..off + 4].try_into().expect("ok"),
        ));
    }
    out
}

#[test]
fn extended_query_parse_bind_describe_execute_text_binary_and_suspension() {
    let db = Database::in_memory().expect("ok");
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            ..Default::default()
        },
    )
    .expect("ok");
    let mut c = ExtClient::connect_plain(handle.local_addr(), "app", None).expect("ok");

    // Create table via Simple Query.
    let (msgs, status) = c.simple_query(
        "CREATE TABLE IF NOT EXISTS users (\
            id INT PRIMARY KEY, \
            name TEXT NOT NULL, \
            score FLOAT, \
            active BOOL NOT NULL\
        )",
    );
    assert_eq!(status, b'I');
    assert!(msgs.iter().any(|m| m.tag == b'C'));

    // 1. Named prepared INSERT with mixed binary (INT4/FLOAT8/BOOL) and text (TEXT) parameters.
    c.send_parse(
        "ins_user",
        "INSERT INTO users VALUES ($1, $2, $3, $4)",
        &[23, 25, 701, 16], // INT4, TEXT, FLOAT8, BOOL
    );
    c.send_describe(b'S', "ins_user");
    c.send_sync();
    let (msgs, status) = c.read_until_ready();
    assert_eq!(status, b'I');
    assert_eq!(msgs[0].tag, b'1'); // ParseComplete
    assert_eq!(msgs[1].tag, b't'); // ParameterDescription
    assert_eq!(parse_param_desc(&msgs[1].body), vec![23, 25, 701, 16]);
    assert_eq!(msgs[2].tag, b'n'); // NoData

    for (id, name, score, active) in [
        (1_i32, "Alice", Some(9.5_f64), true),
        (2, "Bob", None, false),
        (3, "Carol", Some(7.25), true),
        (4, "Dave", Some(8.0), true),
        (5, "Eve", Some(6.5), false),
    ] {
        let id_b = id.to_be_bytes();
        let score_b = score.map(f64::to_be_bytes);
        let active_b = [u8::from(active)];
        c.send_bind(
            "",
            "ins_user",
            &[1, 0, 1, 1],
            &[
                Some(&id_b),
                Some(name.as_bytes()),
                score_b.as_ref().map(<[u8; 8]>::as_slice),
                Some(&active_b),
            ],
            &[],
        );
        c.send_execute("", 0);
        c.send_sync();
        let (msgs, status) = c.read_until_ready();
        assert_eq!(status, b'I');
        assert_eq!(msgs[0].tag, b'2'); // BindComplete
        assert_eq!(msgs[1].tag, b'C');
        assert_eq!(
            String::from_utf8_lossy(&msgs[1].body).trim_end_matches('\0'),
            "INSERT 0 1"
        );
    }

    // 2. Named prepared SELECT with inferred parameter OIDs (client passes empty OID slice).
    c.send_parse(
        "get_user",
        "SELECT id, name, score, active FROM users WHERE id = $1",
        &[],
    );
    c.send_describe(b'S', "get_user");
    c.send_sync();
    let (msgs, status) = c.read_until_ready();
    assert_eq!(status, b'I');
    assert_eq!(msgs[0].tag, b'1');
    assert_eq!(parse_param_desc(&msgs[1].body), vec![20]); // inferred INT8OID
    assert_eq!(
        parse_row_desc(&msgs[2].body),
        vec![
            ("id".to_owned(), 20, 0),
            ("name".to_owned(), 25, 0),
            ("score".to_owned(), 701, 0),
            ("active".to_owned(), 16, 0),
        ]
    );

    // Execute "get_user" with BINARY param and BINARY result columns (like tokio-postgres/sqlx).
    let id1 = 1_i64.to_be_bytes();
    c.send_bind("", "get_user", &[1], &[Some(&id1)], &[1]);
    c.send_describe(b'P', "");
    c.send_execute("", 0);
    c.send_sync();
    let (msgs, status) = c.read_until_ready();
    assert_eq!(status, b'I');
    assert_eq!(msgs[0].tag, b'2');
    assert_eq!(
        parse_row_desc(&msgs[1].body),
        vec![
            ("id".to_owned(), 20, 1),
            ("name".to_owned(), 25, 1),
            ("score".to_owned(), 701, 1),
            ("active".to_owned(), 16, 1),
        ]
    );
    assert_eq!(msgs[2].tag, b'D');
    let row = parse_data_row(&msgs[2].body);
    assert_eq!(row[0].as_deref(), Some(1_i64.to_be_bytes().as_slice()));
    assert_eq!(row[1].as_deref(), Some(b"Alice".as_slice()));
    assert_eq!(row[2].as_deref(), Some(9.5_f64.to_be_bytes().as_slice()));
    assert_eq!(row[3].as_deref(), Some([1u8].as_slice()));
    assert_eq!(msgs[3].tag, b'C');

    // Execute "get_user" for Bob (NULL score) in TEXT format (like psycopg).
    c.send_bind("", "get_user", &[0], &[Some(b"2")], &[0]);
    c.send_execute("", 0);
    c.send_sync();
    let (msgs, status) = c.read_until_ready();
    assert_eq!(status, b'I');
    let row = parse_data_row(&msgs[1].body);
    assert_eq!(row[0].as_deref(), Some(b"2".as_slice()));
    assert_eq!(row[1].as_deref(), Some(b"Bob".as_slice()));
    assert_eq!(row[2], None);
    assert_eq!(row[3].as_deref(), Some(b"f".as_slice()));

    // 3. Portal pagination with max_rows = 2 -> PortalSuspended ('s') twice, then CommandComplete.
    c.send_parse("all_users", "SELECT id FROM users ORDER BY id ASC", &[]);
    c.send_bind("p1", "all_users", &[], &[], &[0]);
    c.send_execute("p1", 2);
    c.send_sync();
    let (msgs, _) = c.read_until_ready();
    assert_eq!(msgs.iter().filter(|m| m.tag == b'D').count(), 2);
    assert_eq!(msgs.last().expect("ok").tag, b's'); // PortalSuspended

    c.send_execute("p1", 2);
    c.send_sync();
    let (msgs, _) = c.read_until_ready();
    assert_eq!(msgs.iter().filter(|m| m.tag == b'D').count(), 2);
    assert_eq!(msgs.last().expect("ok").tag, b's');

    c.send_execute("p1", 2);
    c.send_sync();
    let (msgs, _) = c.read_until_ready();
    assert_eq!(msgs.iter().filter(|m| m.tag == b'D').count(), 1);
    assert_eq!(msgs.last().expect("ok").tag, b'C');

    // 4. Close prepared statement -> CloseComplete, then Bind fails cleanly.
    c.send_close(b'S', "get_user");
    c.send_sync();
    let (msgs, status) = c.read_until_ready();
    assert_eq!(status, b'I');
    assert_eq!(msgs[0].tag, b'3');

    c.send_bind("", "get_user", &[], &[], &[]);
    c.send_execute("", 0);
    c.send_sync();
    let (msgs, status) = c.read_until_ready();
    assert_eq!(status, b'I');
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0].tag, b'E');

    c.terminate();
    handle.shutdown().expect("ok");
}

#[test]
fn extended_query_error_recovery_and_aborted_transaction_pin_release() {
    let db = Database::in_memory().expect("ok");
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            ..Default::default()
        },
    )
    .expect("ok");
    let mut c = ExtClient::connect_plain(handle.local_addr(), "app", None).expect("ok");
    c.simple_query("CREATE TABLE t (id INT PRIMARY KEY)");

    // Pipelined syntax error in Parse skips Bind/Execute until Sync, then recovers cleanly.
    c.send_parse("", "SELECT * FROM (BROKEN", &[]);
    c.send_bind("", "", &[], &[], &[]);
    c.send_execute("", 0);
    c.send_sync();
    let (msgs, status) = c.read_until_ready();
    assert_eq!(status, b'I');
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0].tag, b'E');

    // Inside BEGIN: statement error rolls back immediately (releasing pin), reports Ready('E'),
    // rejects follow-up query with 25P02, and recovers on ROLLBACK.
    let (_, status) = c.simple_query("BEGIN");
    assert_eq!(status, b'T');
    assert_eq!(
        handle
            .database_metrics()
            .engine
            .retention
            .ages
            .read_write
            .count,
        1
    );

    let (msgs, status) = c.simple_query("SELECT * FROM nonexistent_table");
    assert_eq!(status, b'E');
    assert_eq!(msgs[0].tag, b'E');
    assert_eq!(
        handle
            .database_metrics()
            .engine
            .retention
            .ages
            .read_write
            .count,
        0,
        "aborted txn must release its MVCC snapshot pin immediately"
    );

    let (msgs, status) = c.simple_query("SELECT 1");
    assert_eq!(status, b'E');
    assert!(
        parse_error_code_and_msg(&msgs[0].body).starts_with("25P02:"),
        "expected 25P02, got {}",
        parse_error_code_and_msg(&msgs[0].body)
    );

    let (msgs, status) = c.simple_query("ROLLBACK");
    assert_eq!(status, b'I');
    assert_eq!(msgs[0].tag, b'C');

    // Next query succeeds normally.
    let (msgs, status) = c.simple_query("SELECT 42");
    assert_eq!(status, b'I');
    assert!(msgs.iter().any(|m| m.tag == b'D'));

    c.terminate();
    handle.shutdown().expect("ok");
}

#[cfg(feature = "tls")]
#[test]
#[allow(clippy::disallowed_methods)]
fn auth_tls_handshake_and_require_tls_enforcement() {
    let cert_dir = tempfile::tempdir().expect("ok");
    let ca_key = cert_dir.path().join("ca.key");
    let ca_cert = cert_dir.path().join("ca.crt");
    let srv_key = cert_dir.path().join("server.key");
    let srv_csr = cert_dir.path().join("server.csr");
    let srv_cert = cert_dir.path().join("server.crt");
    let ext_file = cert_dir.path().join("server.ext");
    std::fs::write(
        &ext_file,
        "basicConstraints=CA:FALSE\nkeyUsage=digitalSignature,keyEncipherment\nextendedKeyUsage=serverAuth\nsubjectAltName=DNS:localhost,IP:127.0.0.1\n",
    )
    .expect("write ext");

    let run_openssl = |args: &[&str]| {
        let out = Command::new("openssl")
            .args(args)
            .output()
            .expect("run openssl");
        assert!(
            out.status.success(),
            "openssl {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run_openssl(&[
        "req",
        "-x509",
        "-newkey",
        "ec",
        "-pkeyopt",
        "ec_paramgen_curve:prime256v1",
        "-nodes",
        "-keyout",
        ca_key.to_str().expect("ok"),
        "-out",
        ca_cert.to_str().expect("ok"),
        "-days",
        "1",
        "-subj",
        "/CN=RizzDB Test CA",
        "-addext",
        "basicConstraints=critical,CA:TRUE",
        "-addext",
        "keyUsage=critical,keyCertSign,cRLSign",
    ]);
    run_openssl(&[
        "req",
        "-newkey",
        "ec",
        "-pkeyopt",
        "ec_paramgen_curve:prime256v1",
        "-nodes",
        "-keyout",
        srv_key.to_str().expect("ok"),
        "-out",
        srv_csr.to_str().expect("ok"),
        "-subj",
        "/CN=localhost",
    ]);
    run_openssl(&[
        "x509",
        "-req",
        "-in",
        srv_csr.to_str().expect("ok"),
        "-CA",
        ca_cert.to_str().expect("ok"),
        "-CAkey",
        ca_key.to_str().expect("ok"),
        "-CAcreateserial",
        "-out",
        srv_cert.to_str().expect("ok"),
        "-days",
        "1",
        "-extfile",
        ext_file.to_str().expect("ok"),
    ]);

    let tls = TlsConfig::from_pem_files(&srv_cert, &srv_key, true).expect("ok");
    let ca_pem = std::fs::read(&ca_cert).expect("read ca cert");
    let db = Database::in_memory().expect("ok");
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            auth: Some(AuthConfig {
                user: Some("rizz".to_owned()),
                password: "super-secret-password".to_owned(),
            }),
            tls: Some(tls),
            ..Default::default()
        },
    )
    .expect("ok");
    let addr = handle.local_addr();

    // 1. Plaintext client rejected because require_tls = true.
    let err = ExtClient::connect_plain(addr, "rizz", Some("super-secret-password"))
        .err()
        .expect("plaintext should fail");
    assert!(err.starts_with("28000:"), "got {err}");

    // 2. TLS with wrong password rejected with 28P01.
    let err = ExtClient::connect_tls(addr, &ca_pem, "rizz", Some("wrong"))
        .err()
        .expect("wrong password should fail");
    assert!(err.starts_with("28P01:"), "got {err}");

    // 3. TLS with wrong username rejected with 28P01.
    let err = ExtClient::connect_tls(addr, &ca_pem, "other", Some("super-secret-password"))
        .err()
        .expect("wrong user should fail");
    assert!(err.starts_with("28P01:"), "got {err}");

    // 4. TLS with valid credentials succeeds and executes Extended Query with expressions.
    let mut c = ExtClient::connect_tls(addr, &ca_pem, "rizz", Some("super-secret-password"))
        .expect("valid TLS + auth");
    c.simple_query("CREATE TABLE IF NOT EXISTS sales (id INT PRIMARY KEY, qty INT, price INT)");
    c.simple_query("INSERT INTO sales VALUES (1, 2, 300), (2, 4, 150)");

    c.send_parse("rev", "SELECT SUM(qty * price) AS total FROM sales", &[]);
    c.send_bind("", "rev", &[], &[], &[1]);
    c.send_execute("", 0);
    c.send_sync();
    let (msgs, status) = c.read_until_ready();
    assert_eq!(status, b'I');
    let row_msg = msgs.iter().find(|m| m.tag == b'D').expect("DataRow");
    let cells = parse_data_row(&row_msg.body);
    assert_eq!(cells[0].as_deref(), Some(1200_i64.to_be_bytes().as_slice()));

    assert_eq!(handle.server_metrics().auth_failures, 3);
    c.terminate();
    handle.shutdown().expect("ok");
}

#[test]
fn idle_in_transaction_and_connection_timeouts_release_pins() {
    let db = Database::in_memory().expect("ok");
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            idle_in_transaction_timeout: Some(Duration::from_millis(250)),
            connection_timeout: Some(Duration::from_millis(500)),
            ..Default::default()
        },
    )
    .expect("ok");
    let addr = handle.local_addr();

    // Client 1 opens a transaction and sits idle -> terminated with 25P03 and pin freed.
    let mut c1 = ExtClient::connect_plain(addr, "app", None).expect("ok");
    let (_, status) = c1.simple_query("BEGIN");
    assert_eq!(status, b'T');
    assert_eq!(
        handle
            .database_metrics()
            .engine
            .retention
            .ages
            .read_write
            .count,
        1
    );

    let msg = c1.read_msg().expect("expected FATAL 25P03");
    assert_eq!(msg.tag, b'E');
    let err = parse_error_code_and_msg(&msg.body);
    assert!(err.starts_with("25P03:"), "expected 25P03, got {err}");

    // Give the connection thread a moment to finish cleanup and verify pin is released.
    thread::sleep(Duration::from_millis(50));
    assert_eq!(
        handle
            .database_metrics()
            .engine
            .retention
            .ages
            .read_write
            .count,
        0
    );
    assert_eq!(handle.server_metrics().idle_txn_timeouts, 1);

    // Client 2 sits idle outside a transaction -> terminated with 57P01.
    let mut c2 = ExtClient::connect_plain(addr, "app", None).expect("ok");
    let msg = c2.read_msg().expect("expected FATAL 57P01");
    assert_eq!(msg.tag, b'E');
    let err = parse_error_code_and_msg(&msg.body);
    assert!(err.starts_with("57P01:"), "expected 57P01, got {err}");
    assert_eq!(handle.server_metrics().connection_timeouts, 1);

    handle.shutdown().expect("ok");
}

#[test]
fn online_backup_command_and_metrics_http_endpoint() {
    let data_dir = tempfile::tempdir().expect("ok");
    let backup_dir = tempfile::tempdir().expect("ok");
    let db = Database::create_with(data_dir.path(), DatabaseConfig::embedded()).expect("ok");
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            metrics_addr: Some("127.0.0.1:0".to_owned()),
            backup_root: Some(backup_dir.path().to_path_buf()),
            ..Default::default()
        },
    )
    .expect("ok");

    let mut c = ExtClient::connect_plain(handle.local_addr(), "app", None).expect("ok");
    c.simple_query("CREATE TABLE items (id INT PRIMARY KEY, name TEXT NOT NULL)");
    c.simple_query("INSERT INTO items VALUES (1, 'hammer'), (2, 'wrench')");

    let backup_sql = format!("BACKUP TO '{}'", backup_dir.path().display());
    let (msgs, status) = c.simple_query(&backup_sql);
    assert_eq!(status, b'I');
    let row_msg = msgs
        .iter()
        .find(|m| m.tag == b'D')
        .expect("backup report row");
    let cells = parse_data_row(&row_msg.body);
    assert_eq!(cells.len(), 4);

    // Verify HTTP /healthz, /metrics, and /metrics.json endpoints.
    let maddr = handle.metrics_addr().expect("metrics addr");
    let health = http_get(maddr, "/healthz");
    assert!(health.starts_with("HTTP/1.1 200 OK"), "{health}");
    assert!(health.ends_with("ok\n"), "{health}");

    let prom = http_get(maddr, "/metrics");
    assert!(prom.starts_with("HTTP/1.1 200 OK"), "{prom}");
    for expected in [
        "rizzdb_wal_appended_bytes_total",
        "rizzdb_wal_retained_bytes",
        "rizzdb_gc_passes_total",
        "rizzdb_server_connections_total",
        "rizzdb_server_queries_total",
    ] {
        assert!(prom.contains(expected), "missing {expected} in:\n{prom}");
    }

    let json = http_get(maddr, "/metrics.json");
    assert!(json.starts_with("HTTP/1.1 200 OK"), "{json}");
    assert!(json.contains("\"wal\":"), "{json}");
    assert!(json.contains("\"server\":"), "{json}");

    c.terminate();
    handle.shutdown().expect("ok");

    // Reopen the backup directory as a brand-new Database and verify all rows survived.
    let restored = Database::open(backup_dir.path()).expect("ok");
    let rows = restored
        .query("SELECT id, name FROM items ORDER BY id ASC")
        .expect("ok");
    assert_eq!(rows.len(), 2);
    assert_eq!(rows.row(0).get_str("name").expect("ok"), Some("hammer"));
    assert_eq!(rows.row(1).get_str("name").expect("ok"), Some("wrench"));
    restored.close().expect("ok");
}

fn http_get(addr: SocketAddr, path: &str) -> String {
    let mut s = TcpStream::connect(addr).expect("connect metrics");
    s.set_read_timeout(Some(Duration::from_secs(5)))
        .expect("ok");
    write!(s, "GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n").expect("ok");
    s.flush().expect("ok");
    let mut resp = String::new();
    s.read_to_string(&mut resp).expect("ok");
    resp
}

#[test]
fn prepared_in_list_and_statement_cache_invalidation_on_ddl() {
    let db = Database::in_memory().expect("ok");
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            ..Default::default()
        },
    )
    .expect("ok");
    let mut c = ExtClient::connect_plain(handle.local_addr(), "app", None).expect("ok");
    c.simple_query(
        "CREATE TABLE items (id INT PRIMARY KEY, name TEXT NOT NULL, price INT NOT NULL)",
    );
    let mut inserts = String::from("INSERT INTO items VALUES ");
    for i in 1..=80 {
        if i > 1 {
            inserts.push_str(", ");
        }
        inserts.push_str(&format!("({i}, 'item-{i:03}', {})", i * 10));
    }
    let (_, status) = c.simple_query(&inserts);
    assert_eq!(status, b'I');

    // 1. Literal IN(50) over Simple Query (buffered multi-row response + PkInList fast path).
    let ids_50 = (1..=50)
        .map(|i| i.to_string())
        .collect::<Vec<_>>()
        .join(",");
    let (msgs, status) = c.simple_query(&format!(
        "SELECT id, name, price FROM items WHERE id IN ({ids_50})"
    ));
    assert_eq!(status, b'I');
    let data_rows: Vec<_> = msgs.iter().filter(|m| m.tag == b'D').collect();
    assert_eq!(data_rows.len(), 50);

    // 2. Parameterized IN($1..$20) prepared once and executed twice (hits cached statement desc)
    // in both text and binary result formats.
    let placeholders = (1..=20)
        .map(|i| format!("${i}"))
        .collect::<Vec<_>>()
        .join(",");
    c.send_parse(
        "get_many",
        &format!("SELECT id, name, price FROM items WHERE id IN ({placeholders})"),
        &[],
    );
    c.send_describe(b'S', "get_many");
    c.send_sync();
    let (msgs, status) = c.read_until_ready();
    assert_eq!(status, b'I');
    assert_eq!(msgs[0].tag, b'1'); // ParseComplete

    for (base, fmt) in [(1i64, 0i16), (41i64, 1i16)] {
        let param_strings: Vec<String> = (base..base + 20).map(|i| i.to_string()).collect();
        let param_refs: Vec<Option<&[u8]>> =
            param_strings.iter().map(|s| Some(s.as_bytes())).collect();
        c.send_bind("", "get_many", &[0], &param_refs, &[fmt]);
        c.send_execute("", 0);
        c.send_sync();
        let (msgs, status) = c.read_until_ready();
        assert_eq!(status, b'I');
        assert_eq!(msgs[0].tag, b'2'); // BindComplete
        let rows: Vec<_> = msgs.iter().filter(|m| m.tag == b'D').collect();
        assert_eq!(rows.len(), 20);
        if fmt == 1 {
            let first = parse_data_row(&rows[0].body);
            let id = i64::from_be_bytes(first[0].as_deref().unwrap().try_into().unwrap());
            assert!((base..base + 20).contains(&id));
        }
    }

    // 3. Cached statement description must invalidate after ALTER TABLE ADD COLUMN.
    c.send_parse("star_one", "SELECT * FROM items WHERE id = $1", &[]);
    c.send_describe(b'S', "star_one");
    c.send_sync();
    let (msgs, status) = c.read_until_ready();
    assert_eq!(status, b'I');
    let desc_before = msgs.iter().find(|m| m.tag == b'T').expect("RowDescription");
    assert_eq!(parse_row_desc(&desc_before.body).len(), 3);

    let (_, status) = c.simple_query("ALTER TABLE items ADD COLUMN note TEXT");
    assert_eq!(status, b'I');

    c.send_describe(b'S', "star_one");
    c.send_sync();
    let (msgs, status) = c.read_until_ready();
    assert_eq!(status, b'I');
    let desc_after = msgs.iter().find(|m| m.tag == b'T').expect("RowDescription");
    let cols_after = parse_row_desc(&desc_after.body);
    assert_eq!(cols_after.len(), 4);
    assert_eq!(cols_after[3].0, "note");

    c.terminate();
    handle.shutdown().expect("ok");
}
