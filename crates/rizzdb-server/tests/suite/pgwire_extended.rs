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
use rizzdb_server::TlsConfig;
use rizzdb_server::{
    AuthConfig, AuthMethod, DEFAULT_MAX_CONNECTIONS, DEFAULT_QUERY_MEMORY_LIMIT,
    DEFAULT_STATEMENT_TIMEOUT, Server, ServerConfig,
};
#[cfg(feature = "tls")]
use rustls::pki_types::{CertificateDer, ServerName, pem::PemObject};
#[cfg(feature = "tls")]
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};

enum TestStream {
    Plain(TcpStream),
    #[cfg(feature = "tls")]
    Tls(Box<StreamOwned<ClientConnection, TcpStream>>),
}

impl TestStream {
    fn set_read_timeout(&self, timeout: Option<Duration>) -> std::io::Result<()> {
        match self {
            Self::Plain(s) => s.set_read_timeout(timeout),
            #[cfg(feature = "tls")]
            Self::Tls(s) => s.sock.set_read_timeout(timeout),
        }
    }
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
    backend_key: Option<(u32, u32)>,
}

impl ExtClient {
    fn connect_plain(addr: SocketAddr, user: &str, password: Option<&str>) -> Result<Self, String> {
        let tcp = TcpStream::connect(addr).expect("connect");
        tcp.set_nodelay(true).expect("nodelay");
        tcp.set_read_timeout(Some(Duration::from_secs(5)))
            .expect("ok");
        let mut client = Self {
            stream: TestStream::Plain(tcp),
            backend_key: None,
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
        tcp.set_nodelay(true).expect("nodelay");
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
            backend_key: None,
        };
        client.startup(user, password)?;
        Ok(client)
    }

    fn connect_tls_scram_plus(
        addr: SocketAddr,
        ca_cert_pem: &[u8],
        user: &str,
        password: &str,
        downgrade_y: bool,
    ) -> Result<Self, String> {
        let mut tcp = TcpStream::connect(addr).expect("connect");
        tcp.set_nodelay(true).expect("nodelay");
        tcp.set_read_timeout(Some(Duration::from_secs(5)))
            .expect("ok");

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
        let leaf_der = tls
            .conn
            .peer_certificates()
            .and_then(|c| c.first())
            .expect("server leaf cert")
            .as_ref()
            .to_vec();
        let cert_hash = scram_sha256(&leaf_der);

        let mut client = Self {
            stream: TestStream::Tls(Box::new(tls)),
            backend_key: None,
        };
        let mut body = Vec::new();
        body.extend_from_slice(&196_608_i32.to_be_bytes());
        body.extend_from_slice(b"user\0");
        body.extend_from_slice(user.as_bytes());
        body.push(0);
        body.extend_from_slice(b"database\0rizzdb\0\0");
        let len = (body.len() + 4) as i32;
        client.stream.write_all(&len.to_be_bytes()).expect("ok");
        client.stream.write_all(&body).expect("ok");
        client.stream.flush().expect("ok");

        let bare = format!("n={user},r=plusClientNonce12345");
        let mut expected_server_sig: Option<String> = None;
        loop {
            let msg = client.read_msg().expect("ok");
            match msg.tag {
                b'R' => {
                    let code = i32::from_be_bytes(msg.body[0..4].try_into().expect("ok"));
                    match code {
                        0 => {}
                        10 => {
                            let mechs = std::str::from_utf8(&msg.body[4..]).expect("utf8");
                            assert!(
                                mechs.split('\0').any(|m| m == "SCRAM-SHA-256-PLUS"),
                                "expected SCRAM-SHA-256-PLUS over TLS, got {mechs:?}"
                            );
                            let (mech, gs2) = if downgrade_y {
                                (&b"SCRAM-SHA-256\0"[..], "y,,")
                            } else {
                                (&b"SCRAM-SHA-256-PLUS\0"[..], "p=tls-server-end-point,,")
                            };
                            let client_first = format!("{gs2}{bare}");
                            let mut init = Vec::new();
                            init.extend_from_slice(mech);
                            init.extend_from_slice(&(client_first.len() as i32).to_be_bytes());
                            init.extend_from_slice(client_first.as_bytes());
                            client.send_msg(b'p', &init);
                            client.stream.flush().expect("ok");
                        }
                        11 => {
                            let server_first = std::str::from_utf8(&msg.body[4..]).expect("utf8");
                            let mut c_raw = b"p=tls-server-end-point,,".to_vec();
                            c_raw.extend_from_slice(&cert_hash);
                            let c_b64 = scram_b64_encode(&c_raw);
                            let (client_final, server_v) = scram_compute_client_final_cb(
                                &bare,
                                server_first,
                                password,
                                &c_b64,
                            );
                            expected_server_sig = Some(server_v);
                            client.send_msg(b'p', client_final.as_bytes());
                            client.stream.flush().expect("ok");
                        }
                        12 => {
                            let server_final = std::str::from_utf8(&msg.body[4..]).expect("utf8");
                            assert_eq!(Some(server_final), expected_server_sig.as_deref());
                        }
                        other => panic!("unexpected auth code {other}"),
                    }
                }
                b'K' => {
                    let pid = u32::from_be_bytes(msg.body[0..4].try_into().expect("ok"));
                    let key = u32::from_be_bytes(msg.body[4..8].try_into().expect("ok"));
                    client.backend_key = Some((pid, key));
                }
                b'E' => return Err(parse_error_code_and_msg(&msg.body)),
                b'Z' => return Ok(client),
                _ => {}
            }
        }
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

        let mut scram_client_first_bare = String::new();
        let mut expected_server_sig: Option<String> = None;
        let mut saw_sasl_final = false;

        loop {
            let msg = self.read_msg().map_err(|e| e.to_string())?;
            match msg.tag {
                b'R' => {
                    let code = i32::from_be_bytes(msg.body[0..4].try_into().expect("ok"));
                    match code {
                        0 => {
                            if let Some(exp) = &expected_server_sig {
                                assert!(
                                    saw_sasl_final,
                                    "server sent AuthenticationOk without AuthenticationSASLFinal ({exp})"
                                );
                            }
                        }
                        3 => {
                            let pw = password.unwrap_or("");
                            let mut pw_body = pw.as_bytes().to_vec();
                            pw_body.push(0);
                            self.send_msg(b'p', &pw_body);
                            self.stream.flush().expect("ok");
                        }
                        10 => {
                            let mechs = std::str::from_utf8(&msg.body[4..]).expect("utf8");
                            assert!(
                                mechs.split('\0').any(|m| m == "SCRAM-SHA-256"),
                                "expected SCRAM-SHA-256 mechanism, got {mechs:?}"
                            );
                            scram_client_first_bare = format!("n={user},r=testClientNonce12345");
                            let client_first = format!("n,,{scram_client_first_bare}");
                            let mut body = Vec::new();
                            body.extend_from_slice(b"SCRAM-SHA-256\0");
                            body.extend_from_slice(&(client_first.len() as i32).to_be_bytes());
                            body.extend_from_slice(client_first.as_bytes());
                            self.send_msg(b'p', &body);
                            self.stream.flush().expect("ok");
                        }
                        11 => {
                            let server_first = std::str::from_utf8(&msg.body[4..]).expect("utf8");
                            let (client_final, server_v) = scram_compute_client_final(
                                &scram_client_first_bare,
                                server_first,
                                password.unwrap_or(""),
                            );
                            expected_server_sig = Some(server_v);
                            self.send_msg(b'p', client_final.as_bytes());
                            self.stream.flush().expect("ok");
                        }
                        12 => {
                            let server_final = std::str::from_utf8(&msg.body[4..]).expect("utf8");
                            assert_eq!(
                                Some(server_final),
                                expected_server_sig.as_deref(),
                                "server SCRAM-SHA-256 signature mismatch"
                            );
                            saw_sasl_final = true;
                        }
                        other => panic!("unexpected auth code {other}"),
                    }
                }
                b'K' => {
                    let pid = u32::from_be_bytes(msg.body[0..4].try_into().expect("ok"));
                    let key = u32::from_be_bytes(msg.body[4..8].try_into().expect("ok"));
                    self.backend_key = Some((pid, key));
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
    assert_eq!(parse_param_desc(&msgs[1].body), vec![23]); // inferred INT4OID
    assert_eq!(
        parse_row_desc(&msgs[2].body),
        vec![
            ("id".to_owned(), 23, 0),
            ("name".to_owned(), 25, 0),
            ("score".to_owned(), 701, 0),
            ("active".to_owned(), 16, 0),
        ]
    );

    // Execute "get_user" with BINARY param and BINARY result columns (like tokio-postgres/sqlx).
    let id1 = 1_i32.to_be_bytes();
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
            ("id".to_owned(), 23, 1),
            ("name".to_owned(), 25, 1),
            ("score".to_owned(), 701, 1),
            ("active".to_owned(), 16, 1),
        ]
    );
    assert_eq!(msgs[2].tag, b'D');
    let row = parse_data_row(&msgs[2].body);
    assert_eq!(row[0].as_deref(), Some(1_i32.to_be_bytes().as_slice()));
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

    // 3. Portal pagination across Sync (inside BEGIN per PostgreSQL portal lifetime rules) ->
    //    PortalSuspended ('s') twice, then CommandComplete.
    let (_, status) = c.simple_query("BEGIN");
    assert_eq!(status, b'T');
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
    let (_, status) = c.simple_query("COMMIT");
    assert_eq!(status, b'I');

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
            auth: Some(AuthConfig::scram_sha256(
                Some("rizz".to_owned()),
                "super-secret-password",
            )),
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

    // 5. Over-the-wire TLS SCRAM-SHA-256-PLUS with tls-server-end-point channel binding succeeds.
    let mut c_plus =
        ExtClient::connect_tls_scram_plus(addr, &ca_pem, "rizz", "super-secret-password", false)
            .expect("SCRAM-SHA-256-PLUS over TLS");
    let (_, st) = c_plus.simple_query("SELECT 1");
    assert_eq!(st, b'I');
    c_plus.terminate();

    // 6. Over-the-wire GS2 `y` downgrade on SCRAM-SHA-256 over TLS is rejected with 28P01.
    let err =
        ExtClient::connect_tls_scram_plus(addr, &ca_pem, "rizz", "super-secret-password", true)
            .err()
            .expect("GS2 y downgrade must fail");
    assert!(err.starts_with("28P01:"), "got {err}");

    handle.shutdown().expect("ok");
}

#[test]
fn idle_in_transaction_and_connection_timeouts_release_pins() {
    let db = Database::in_memory().expect("ok");
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            idle_in_transaction_timeout: Some(Duration::from_millis(80)),
            connection_timeout: Some(Duration::from_millis(120)),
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

    // Poll briefly until the connection thread finishes cleanup and releases the pin.
    for _ in 0..400 {
        if handle
            .database_metrics()
            .engine
            .retention
            .ages
            .read_write
            .count
            == 0
        {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        handle
            .database_metrics()
            .engine
            .retention
            .ages
            .read_write
            .count,
        0,
        "pin not released after idle_in_transaction_timeout"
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
            allow_maintenance: true,
            ..Default::default()
        },
    )
    .expect("ok");

    let mut c = ExtClient::connect_plain(handle.local_addr(), "app", None).expect("ok");
    c.simple_query("CREATE TABLE items (id INT PRIMARY KEY, name TEXT NOT NULL)");
    c.simple_query("INSERT INTO items VALUES (1, 'hammer'), (2, 'wrench')");

    // Extended Query enforces the same confinement checks as Simple Query.
    let outside_dir = tempfile::tempdir().expect("ok");
    #[cfg(unix)]
    let sym_path = backup_dir.path().join("ext_sym");
    #[cfg(unix)]
    std::os::unix::fs::symlink(outside_dir.path(), &sym_path).expect("ok");
    let mut bad_cases = vec![
        "BACKUP TO '../escape'".to_owned(),
        format!("BACKUP TO '{}2/snap'", backup_dir.path().display()),
        format!("BACKUP TO '{}'", outside_dir.path().display()),
    ];
    #[cfg(unix)]
    bad_cases.push("BACKUP TO 'ext_sym/sub'".to_owned());
    for bad in bad_cases {
        c.send_parse("", &bad, &[]);
        c.send_bind("", "", &[], &[], &[]);
        c.send_execute("", 0);
        c.send_sync();
        let (ext_msgs, ext_status) = c.read_until_ready();
        assert_eq!(ext_status, b'I');
        let err = ext_msgs
            .iter()
            .find(|m| m.tag == b'E')
            .map(|m| parse_error_code_and_msg(&m.body))
            .expect("expected 22P02 error over extended query");
        assert!(err.starts_with("22P02:"), "case {bad}: got {err}");
    }
    #[cfg(unix)]
    {
        assert!(
            std::fs::read_dir(outside_dir.path())
                .unwrap()
                .next()
                .is_none()
        );
        std::fs::remove_file(&sym_path).expect("ok");
    }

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
fn server_metrics_expose_process_runtime_and_storage_telemetry() {
    let data_dir = tempfile::tempdir().expect("tempdir");
    let db = Database::open_or_create(data_dir.path(), rizzdb::DatabaseConfig::embedded())
        .expect("open db");
    db.execute("CREATE TABLE t (id BIGINT PRIMARY KEY, v TEXT)")
        .expect("ddl");
    db.execute("INSERT INTO t VALUES (1, 'hello')")
        .expect("dml");
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            metrics_addr: Some("127.0.0.1:0".to_owned()),
            data_dir: Some(data_dir.path().to_path_buf()),
            ..Default::default()
        },
    )
    .expect("start");
    let maddr = handle.metrics_addr().expect("metrics addr");

    let prom = http_get(maddr, "/metrics");
    assert!(prom.starts_with("HTTP/1.1 200 OK"), "{prom}");
    for expected in [
        "process_start_time_seconds",
        "rizzdb_runtime_info{memory_source=",
        "rizzdb_runtime_cpu_limit",
        "rizzdb_storage_db_total_bytes",
        "rizzdb_storage_db_wal_bytes",
        "rizzdb_storage_db_files",
    ] {
        assert!(prom.contains(expected), "missing {expected} in:\n{prom}");
    }
    #[cfg(target_os = "linux")]
    for expected in [
        "process_cpu_seconds_total",
        "process_cpu_user_seconds_total",
        "process_cpu_system_seconds_total",
        "process_resident_memory_bytes",
        "process_open_fds",
        "process_max_fds",
        "process_threads",
        "rizzdb_runtime_memory_limit_bytes",
        "rizzdb_storage_disk_total_bytes",
        "rizzdb_storage_disk_available_bytes",
    ] {
        assert!(prom.contains(expected), "missing {expected} in:\n{prom}");
    }

    let json_resp = http_get(maddr, "/metrics.json");
    assert!(json_resp.starts_with("HTTP/1.1 200 OK"), "{json_resp}");
    assert!(json_resp.contains("\"process\":{"), "{json_resp}");
    assert!(json_resp.contains("\"runtime\":{"), "{json_resp}");
    assert!(
        json_resp.contains("\"storage\":{\"disk_total_bytes\":"),
        "{json_resp}"
    );
    handle.shutdown().expect("shutdown");

    // In-memory server (data_dir = None) omits storage metrics cleanly.
    let mem_db = Database::in_memory().expect("in-memory");
    let mem_handle = Server::start(
        mem_db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            metrics_addr: Some("127.0.0.1:0".to_owned()),
            ..Default::default()
        },
    )
    .expect("start mem");
    let mem_prom = http_get(mem_handle.metrics_addr().unwrap(), "/metrics");
    assert!(mem_prom.contains("process_start_time_seconds"));
    assert!(!mem_prom.contains("rizzdb_storage_db_total_bytes"));
    let mem_json = http_get(mem_handle.metrics_addr().unwrap(), "/metrics.json");
    assert!(mem_json.contains("\"storage\":null"), "{mem_json}");
    mem_handle.shutdown().expect("shutdown mem");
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
            let id = i64::from(i32::from_be_bytes(
                first[0].as_deref().unwrap().try_into().unwrap(),
            ));
            assert!((base..base + 20).contains(&id));
        }
    }

    // 3. A described statement whose result DDL changes fails (`0A000`, as in PostgreSQL)
    // instead of sending rows its client decodes with the old description; a new `Parse`
    // describes the new columns.
    c.send_parse("star_one", "SELECT * FROM items WHERE id = $1", &[]);
    c.send_describe(b'S', "star_one");
    c.send_sync();
    let (msgs, status) = c.read_until_ready();
    assert_eq!(status, b'I');
    let desc_before = msgs.iter().find(|m| m.tag == b'T').expect("RowDescription");
    assert_eq!(parse_row_desc(&desc_before.body).len(), 3);

    let (_, status) = c.simple_query("ALTER TABLE items ADD COLUMN note TEXT");
    assert_eq!(status, b'I');

    c.send_bind("", "star_one", &[0], &[Some(b"1".as_slice())], &[0]);
    c.send_execute("", 0);
    c.send_sync();
    let (msgs, status) = c.read_until_ready();
    assert_eq!(status, b'I');
    let err = msgs.iter().find(|m| m.tag == b'E').expect("ErrorResponse");
    let err = parse_error_code_and_msg(&err.body);
    assert!(err.contains("0A000"), "{err}");
    assert!(
        !msgs.iter().any(|m| m.tag == b'D'),
        "no rows under the old description"
    );

    c.send_parse("star_two", "SELECT * FROM items WHERE id = $1", &[]);
    c.send_describe(b'S', "star_two");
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

fn scram_sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a_2f98,
        0x7137_4491,
        0xb5c0_fbcf,
        0xe9b5_dba5,
        0x3956_c25b,
        0x59f1_11f1,
        0x923f_82a4,
        0xab1c_5ed5,
        0xd807_aa98,
        0x1283_5b01,
        0x2431_85be,
        0x550c_7dc3,
        0x72be_5d74,
        0x80de_b1fe,
        0x9bdc_06a7,
        0xc19b_f174,
        0xe49b_69c1,
        0xefbe_4786,
        0x0fc1_9dc6,
        0x240c_a1cc,
        0x2de9_2c6f,
        0x4a74_84aa,
        0x5cb0_a9dc,
        0x76f9_88da,
        0x983e_5152,
        0xa831_c66d,
        0xb003_27c8,
        0xbf59_7fc7,
        0xc6e0_0bf3,
        0xd5a7_9147,
        0x06ca_6351,
        0x1429_2967,
        0x27b7_0a85,
        0x2e1b_2138,
        0x4d2c_6dfc,
        0x5338_0d13,
        0x650a_7354,
        0x766a_0abb,
        0x81c2_c92e,
        0x9272_2c85,
        0xa2bf_e8a1,
        0xa81a_664b,
        0xc24b_8b70,
        0xc76c_51a3,
        0xd192_e819,
        0xd699_0624,
        0xf40e_3585,
        0x106a_a070,
        0x19a4_c116,
        0x1e37_6c08,
        0x2748_774c,
        0x34b0_bcb5,
        0x391c_0cb3,
        0x4ed8_aa4a,
        0x5b9c_ca4f,
        0x682e_6ff3,
        0x748f_82ee,
        0x78a5_636f,
        0x84c8_7814,
        0x8cc7_0208,
        0x90be_fffa,
        0xa450_6ceb,
        0xbef9_a3f7,
        0xc671_78f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09_e667,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let pad_len = (64 - ((data.len() + 9) % 64)) % 64;
    let mut msg = Vec::with_capacity(data.len() + 1 + pad_len + 8);
    msg.extend_from_slice(data);
    msg.push(0x80);
    msg.resize(msg.len() + pad_len, 0);
    msg.extend_from_slice(&bit_len.to_be_bytes());
    let mut w = [0u32; 64];
    for chunk in msg.as_chunks::<64>().0 {
        for (slot, bytes) in w[..16].iter_mut().zip(chunk.as_chunks::<4>().0) {
            *slot = u32::from_be_bytes(*bytes);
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
        for (&ki, &wi) in K.iter().zip(w.iter()) {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(ki)
                .wrapping_add(wi);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        for (dst, add) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *dst = dst.wrapping_add(add);
        }
    }
    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn scram_hmac(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut kb = [0u8; 64];
    if key.len() > 64 {
        kb[..32].copy_from_slice(&scram_sha256(key));
    } else {
        kb[..key.len()].copy_from_slice(key);
    }
    let mut ipad = Vec::with_capacity(64 + data.len());
    let mut opad = [0u8; 96];
    for i in 0..64 {
        ipad.push(kb[i] ^ 0x36);
        opad[i] = kb[i] ^ 0x5c;
    }
    ipad.extend_from_slice(data);
    opad[64..].copy_from_slice(&scram_sha256(&ipad));
    scram_sha256(&opad)
}

fn scram_b64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 {
            u32::from(chunk[1])
        } else {
            0
        };
        let b2 = if chunk.len() > 2 {
            u32::from(chunk[2])
        } else {
            0
        };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((triple >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(triple & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn scram_b64_decode(input: &str) -> Vec<u8> {
    let val = |b: u8| -> u32 {
        match b {
            b'A'..=b'Z' => u32::from(b - b'A'),
            b'a'..=b'z' => u32::from(b - b'a') + 26,
            b'0'..=b'9' => u32::from(b - b'0') + 52,
            b'+' => 62,
            b'/' => 63,
            _ => panic!("invalid base64 byte {b}"),
        }
    };
    let mut out = Vec::new();
    for chunk in input.as_bytes().as_chunks::<4>().0 {
        let a = val(chunk[0]);
        let b = val(chunk[1]);
        out.push(((a << 2) | (b >> 4)) as u8);
        if chunk[2] != b'=' {
            let c = val(chunk[2]);
            out.push((((b & 0x0f) << 4) | (c >> 2)) as u8);
            if chunk[3] != b'=' {
                let d = val(chunk[3]);
                out.push((((c & 0x03) << 6) | d) as u8);
            }
        }
    }
    out
}

fn scram_compute_client_final(
    client_first_bare: &str,
    server_first: &str,
    password: &str,
) -> (String, String) {
    scram_compute_client_final_cb(client_first_bare, server_first, password, "biws")
}

fn scram_compute_client_final_cb(
    client_first_bare: &str,
    server_first: &str,
    password: &str,
    c_b64: &str,
) -> (String, String) {
    let mut full_nonce = "";
    let mut salt_b64 = "";
    let mut iterations = 0u32;
    for attr in server_first.split(',') {
        if let Some(v) = attr.strip_prefix("r=") {
            full_nonce = v;
        } else if let Some(v) = attr.strip_prefix("s=") {
            salt_b64 = v;
        } else if let Some(v) = attr.strip_prefix("i=") {
            iterations = v.parse().expect("valid iterations");
        }
    }
    let salt = scram_b64_decode(salt_b64);
    let mut sb = Vec::with_capacity(salt.len() + 4);
    sb.extend_from_slice(&salt);
    sb.extend_from_slice(&1u32.to_be_bytes());
    let mut u = scram_hmac(password.as_bytes(), &sb);
    let mut salted = u;
    for _ in 1..iterations {
        u = scram_hmac(password.as_bytes(), &u);
        for (dst, src) in salted.iter_mut().zip(u.iter()) {
            *dst ^= *src;
        }
    }
    let without_proof = format!("c={c_b64},r={full_nonce}");
    let auth_msg = format!("{client_first_bare},{server_first},{without_proof}");
    let client_key = scram_hmac(&salted, b"Client Key");
    let stored_key = scram_sha256(&client_key);
    let client_sig = scram_hmac(&stored_key, auth_msg.as_bytes());
    let mut proof = [0u8; 32];
    for (p, (&ck, &cs)) in proof
        .iter_mut()
        .zip(client_key.iter().zip(client_sig.iter()))
    {
        *p = ck ^ cs;
    }
    let server_key = scram_hmac(&salted, b"Server Key");
    let server_sig = scram_hmac(&server_key, auth_msg.as_bytes());
    (
        format!("{without_proof},p={}", scram_b64_encode(&proof)),
        format!("v={}", scram_b64_encode(&server_sig)),
    )
}

#[test]
fn scram_sha256_and_cleartext_auth_wire_handshake() {
    // 1. Default AuthMethod::ScramSha256 rejects wrong password/user and authenticates valid creds.
    let db = Database::in_memory().expect("ok");
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            auth: Some(AuthConfig::scram_sha256(
                Some("rizz".to_owned()),
                "pencil-secret",
            )),
            ..Default::default()
        },
    )
    .expect("ok");
    let addr = handle.local_addr();

    let err = ExtClient::connect_plain(addr, "rizz", Some("wrong"))
        .err()
        .expect("wrong password must fail");
    assert!(err.starts_with("28P01:"), "got {err}");

    let err = ExtClient::connect_plain(addr, "eve", Some("pencil-secret"))
        .err()
        .expect("wrong user must fail");
    assert!(err.starts_with("28P01:"), "got {err}");

    let mut c = ExtClient::connect_plain(addr, "rizz", Some("pencil-secret")).expect("scram ok");
    let (msgs, status) = c.simple_query("SELECT 42");
    assert_eq!(status, b'I');
    assert!(msgs.iter().any(|m| m.tag == b'D'));
    assert_eq!(handle.server_metrics().auth_failures, 2);
    c.terminate();
    handle.shutdown().expect("ok");

    // 2. Explicit AuthMethod::Cleartext remains supported when requested.
    let db2 = Database::in_memory().expect("ok");
    let handle2 = Server::start(
        db2,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            auth: Some(AuthConfig {
                user: Some("legacy".to_owned()),
                password: "pw".to_owned(),
                method: AuthMethod::Cleartext,
            }),
            ..Default::default()
        },
    )
    .expect("ok");
    let addr2 = handle2.local_addr();
    assert!(ExtClient::connect_plain(addr2, "legacy", Some("bad")).is_err());
    let mut c2 = ExtClient::connect_plain(addr2, "legacy", Some("pw")).expect("cleartext ok");
    let (_, status) = c2.simple_query("SELECT 1");
    assert_eq!(status, b'I');
    c2.terminate();
    handle2.shutdown().expect("ok");
}

#[test]
fn cancel_keys_are_random_and_wrong_key_is_ignored() {
    let db = Database::in_memory().expect("ok");
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            ..Default::default()
        },
    )
    .expect("ok");
    let addr = handle.local_addr();

    let mut keys = std::collections::BTreeSet::new();
    let mut clients = Vec::new();
    for _ in 0..8 {
        let c = ExtClient::connect_plain(addr, "app", None).expect("connect");
        let (pid, key) = c.backend_key.expect("BackendKeyData");
        assert_ne!(key, 0);
        // Must not equal the old predictable formula `0x52495A5A ^ pid.wrapping_mul(0x9E3779B9)`.
        let legacy_predictable = 0x52_49_5A_5A_u32 ^ pid.wrapping_mul(0x9E37_79B9);
        assert_ne!(
            key, legacy_predictable,
            "cancel key must not be predictable"
        );
        keys.insert(key);
        clients.push(c);
    }
    assert!(keys.len() >= 7, "cancel keys must be random: {keys:?}");

    // Send a CancelRequest with the wrong secret_key for client 0 and verify client 0 stays healthy.
    let (target_pid, target_key) = clients[0].backend_key.expect("key");
    let mut cancel_tcp = TcpStream::connect(addr).expect("connect cancel");
    let mut pkt = Vec::with_capacity(16);
    pkt.extend_from_slice(&16_i32.to_be_bytes());
    pkt.extend_from_slice(&80_877_102_i32.to_be_bytes());
    pkt.extend_from_slice(&target_pid.to_be_bytes());
    pkt.extend_from_slice(&(target_key ^ 1).to_be_bytes());
    cancel_tcp.write_all(&pkt).expect("write cancel");
    cancel_tcp.flush().expect("flush cancel");
    drop(cancel_tcp);

    let (msgs, status) = clients[0].simple_query("SELECT 7");
    assert_eq!(status, b'I');
    assert!(msgs.iter().any(|m| m.tag == b'D'));

    for c in clients {
        c.terminate();
    }
    handle.shutdown().expect("ok");
}

#[test]
fn server_config_defaults_enforce_safe_resource_bounds() {
    let cfg = ServerConfig::default();
    assert_eq!(cfg.max_connections, Some(DEFAULT_MAX_CONNECTIONS));
    assert_eq!(
        cfg.max_pre_auth_connections,
        Some(rizzdb_server::DEFAULT_MAX_PRE_AUTH_CONNECTIONS)
    );
    assert_eq!(
        cfg.connection_timeout,
        Some(rizzdb_server::DEFAULT_CONNECTION_TIMEOUT)
    );
    assert_eq!(
        cfg.idle_in_transaction_timeout,
        Some(rizzdb_server::DEFAULT_IDLE_IN_TRANSACTION_TIMEOUT)
    );
    assert_eq!(cfg.statement_timeout, Some(DEFAULT_STATEMENT_TIMEOUT));
    assert_eq!(cfg.query_memory_limit, Some(DEFAULT_QUERY_MEMORY_LIMIT));

    let db = Database::in_memory().expect("ok");
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            ..Default::default()
        },
    )
    .expect("ok");
    assert_eq!(
        handle.database_metrics().query_memory_limit_bytes,
        Some(DEFAULT_QUERY_MEMORY_LIMIT as u64)
    );
    handle.shutdown().expect("ok");
}

#[test]
#[allow(clippy::disallowed_methods)] // static test-hygiene check over tests/*.rs source files
fn server_tests_always_bind_ephemeral_ports() {
    // Every `Server::start` / `ServerConfig` literal across `crates/rizzdb-server/tests/` must
    // set an explicit `listen_addr` (ephemeral `127.0.0.1:0`), never relying on
    // `ServerConfig::default()`'s hardcoded port 5432 (which causes parallel CI port collisions).
    let tests_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let mut stack = vec![tests_dir];
    let mut violations = Vec::new();
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).expect("read tests dir") {
            let path = entry.expect("dir entry").path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            if path.extension().and_then(|e| e.to_str()) != Some("rs") {
                continue;
            }
            let src = std::fs::read_to_string(&path).expect("read test file");
            let mut rest = src.as_str();
            let mut offset = 0usize;
            let cfg_pat = concat!("ServerConfig", " {");
            while let Some(pos) = rest.find(cfg_pat) {
                let start = offset + pos;
                let after = &src[start + cfg_pat.len()..];
                if let Some(end) = after.find('}') {
                    let body = &after[..end];
                    if !body.contains("listen_addr") {
                        let line = src[..start].bytes().filter(|&b| b == b'\n').count() + 1;
                        violations.push(format!(
                            "{}:{line}: ServerConfig literal omits explicit listen_addr",
                            path.display()
                        ));
                    }
                }
                let advance = pos + cfg_pat.len();
                rest = &rest[advance..];
                offset += advance;
            }
            for needle in [
                concat!("Server::start(db, ", "ServerConfig::default())"),
                concat!("Server::start(db, ", "Default::default())"),
            ] {
                if let Some(pos) = src.find(needle) {
                    let line = src[..pos].bytes().filter(|&b| b == b'\n').count() + 1;
                    violations.push(format!(
                        "{}:{line}: `{needle}` binds default port 5432 instead of 127.0.0.1:0",
                        path.display()
                    ));
                }
            }
        }
    }
    assert!(
        violations.is_empty(),
        "rizzdb-server integration tests must bind ephemeral ports:\n{}",
        violations.join("\n")
    );
}

#[test]
fn pgwire_exact_decimal_literals_wire_oids_and_params() {
    let db = Database::in_memory().expect("db");
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            ..Default::default()
        },
    )
    .expect("start");
    let mut c = ExtClient::connect_plain(handle.local_addr(), "rizzdb", None).expect("connect");

    // 1. Untyped fixed-point literal arithmetic returns NUMERIC (OID 1700), not FLOAT8 (701).
    let (msgs, status) = c.simple_query("SELECT 0.1 + 0.2, 0.1 + 0.2 = 0.3");
    assert_eq!(status, b'I');
    let rd = msgs.iter().find(|m| m.tag == b'T').expect("RowDescription");
    let cols = parse_row_desc(&rd.body);
    assert_eq!(cols[0].1, 1700, "0.1 + 0.2 must report NUMERIC OID 1700");
    assert_eq!(cols[1].1, 16, "0.1 + 0.2 = 0.3 must report BOOL OID 16");
    let row = parse_data_row(&msgs.iter().find(|m| m.tag == b'D').unwrap().body);
    assert_eq!(row[0].as_deref(), Some(b"0.3".as_slice()));
    assert_eq!(row[1].as_deref(), Some(b"t".as_slice()));

    // 2. Boundary DECIMAL(18,2) SELECT/UPDATE/DELETE with bare literals and NUMERIC ($1) params.
    let (_, status) =
        c.simple_query("CREATE TABLE bills (id BIGINT PRIMARY KEY, n DECIMAL(18, 2), hit BIGINT)");
    assert_eq!(status, b'I');
    let (_, status) = c.simple_query(
        "INSERT INTO bills VALUES (1, 90071992547409.91, 0), (2, 90071992547409.92, 0), (3, 90071992547409.93, 0)",
    );
    assert_eq!(status, b'I');

    // Bound parameter with exact value selects only id=2; finer-scale param selects 0 rows.
    c.send_parse(
        "sel_bill",
        "SELECT id FROM bills WHERE n = $1 ORDER BY id",
        &[1700],
    );
    c.send_bind("", "sel_bill", &[0], &[Some(b"90071992547409.92")], &[0]);
    c.send_execute("", 0);
    c.send_sync();
    let (msgs, status) = c.read_until_ready();
    assert_eq!(status, b'I');
    let rows: Vec<_> = msgs
        .iter()
        .filter(|m| m.tag == b'D')
        .map(|m| parse_data_row(&m.body))
        .collect();
    assert_eq!(rows, vec![vec![Some(b"2".to_vec())]]);

    c.send_bind("", "sel_bill", &[0], &[Some(b"90071992547409.925")], &[0]);
    c.send_execute("", 0);
    c.send_sync();
    let (msgs, status) = c.read_until_ready();
    assert_eq!(status, b'I');
    assert_eq!(msgs.iter().filter(|m| m.tag == b'D').count(), 0);

    // Bare literal DELETE removes only id=2; id=1 and id=3 survive.
    let (msgs, status) =
        c.simple_query("DELETE FROM bills WHERE n = 90071992547409.92 RETURNING id");
    assert_eq!(status, b'I');
    let deleted: Vec<_> = msgs
        .iter()
        .filter(|m| m.tag == b'D')
        .map(|m| parse_data_row(&m.body))
        .collect();
    assert_eq!(deleted, vec![vec![Some(b"2".to_vec())]]);

    let (msgs, status) = c.simple_query("SELECT id FROM bills ORDER BY id");
    assert_eq!(status, b'I');
    let surviving: Vec<_> = msgs
        .iter()
        .filter(|m| m.tag == b'D')
        .map(|m| parse_data_row(&m.body))
        .collect();
    assert_eq!(
        surviving,
        vec![vec![Some(b"1".to_vec())], vec![Some(b"3".to_vec())]]
    );

    c.terminate();
    handle.shutdown().expect("ok");
}

#[test]
fn pgwire_decimal_avg_and_copy_rounding() {
    let db = Database::in_memory().expect("db");
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            ..Default::default()
        },
    )
    .expect("start");
    let mut c = ExtClient::connect_plain(handle.local_addr(), "rizzdb", None).expect("connect");

    let (_, status) = c.simple_query(
        "CREATE TABLE ledger (id INT PRIMARY KEY, amt NUMERIC(38, 2)); \
         INSERT INTO ledger VALUES (1, 9007199254740993.01), (2, 1.005);",
    );
    assert_eq!(status, b'I');

    // Verify INSERT rounded 1.005 -> 1.01 and lossless text parameter 1.005 does not match 1.01.
    let (msgs, status) = c.simple_query("SELECT amt FROM ledger WHERE id = 2");
    assert_eq!(status, b'I');
    let rows: Vec<_> = msgs
        .iter()
        .filter(|m| m.tag == b'D')
        .map(|m| parse_data_row(&m.body))
        .collect();
    assert_eq!(rows, vec![vec![Some(b"1.01".to_vec())]]);

    c.send_parse("find_amt", "SELECT id FROM ledger WHERE amt = $1", &[1700]);
    c.send_bind("", "find_amt", &[0], &[Some(b"1.005")], &[0]);
    c.send_execute("", 0);
    c.send_sync();
    let (msgs, status) = c.read_until_ready();
    assert_eq!(status, b'I');
    assert_eq!(msgs.iter().filter(|m| m.tag == b'D').count(), 0);

    // AVG(numeric) above 2^53 reports NUMERICOID (1700) and round-trips losslessly in text & binary
    // (`NUMERIC(38, 2)` leaves its average 2 places, docs/internals/sql-and-types.md).
    c.send_parse("avg_wide", "SELECT AVG(amt) FROM ledger WHERE id = 1", &[]);
    c.send_describe(b'S', "avg_wide");
    c.send_sync();
    let (msgs, status) = c.read_until_ready();
    assert_eq!(status, b'I');
    let desc = msgs.iter().find(|m| m.tag == b'T').expect("RowDescription");
    let cols = parse_row_desc(&desc.body);
    assert_eq!(cols.len(), 1);
    assert_eq!(cols[0].1, 1700, "AVG(numeric) must report NUMERICOID 1700");

    // Text format result.
    c.send_bind("", "avg_wide", &[], &[], &[0]);
    c.send_execute("", 0);
    c.send_sync();
    let (msgs, status) = c.read_until_ready();
    assert_eq!(status, b'I');
    let text_rows: Vec<_> = msgs
        .iter()
        .filter(|m| m.tag == b'D')
        .map(|m| parse_data_row(&m.body))
        .collect();
    assert_eq!(text_rows, vec![vec![Some(b"9007199254740993.01".to_vec())]]);

    // Binary format result: decode PG NUMERIC wire bytes back via DataType::decode_pg_binary_oid.
    c.send_bind("", "avg_wide", &[], &[], &[1]);
    c.send_execute("", 0);
    c.send_sync();
    let (msgs, status) = c.read_until_ready();
    assert_eq!(status, b'I');
    let bin_row = msgs
        .iter()
        .find(|m| m.tag == b'D')
        .map(|m| parse_data_row(&m.body))
        .expect("binary DataRow");
    let bin_bytes = bin_row[0].as_deref().expect("non-null NUMERIC bytes");
    let decoded = rizzdb_core::DataType::decode_pg_binary_oid(1700, bin_bytes)
        .expect("oid 1700")
        .expect("valid binary NUMERIC");
    assert_eq!(
        decoded.format_text().as_deref(),
        Some("9007199254740993.01")
    );

    // COPY FROM STDIN rounds excess fractional digits half away from zero and rejects 22003 overflow.
    let (_, status) =
        c.simple_query("CREATE TABLE small_dec (id INT PRIMARY KEY, v NUMERIC(3, 2))");
    assert_eq!(status, b'I');
    c.send_msg(b'Q', b"COPY small_dec FROM STDIN\0");
    let copy_in = c.read_msg().expect("CopyInResponse");
    assert_eq!(copy_in.tag, b'G', "expected CopyInResponse");
    c.send_msg(b'd', b"1\t1.005\n2\t-0.005\n");
    c.send_msg(b'c', b"");
    let (_, status) = c.read_until_ready();
    assert_eq!(status, b'I');
    let (msgs, status) = c.simple_query("SELECT id, v FROM small_dec ORDER BY id");
    assert_eq!(status, b'I');
    let copy_rows: Vec<_> = msgs
        .iter()
        .filter(|m| m.tag == b'D')
        .map(|m| parse_data_row(&m.body))
        .collect();
    assert_eq!(
        copy_rows,
        vec![
            vec![Some(b"1".to_vec()), Some(b"1.01".to_vec())],
            vec![Some(b"2".to_vec()), Some(b"-0.01".to_vec())],
        ]
    );

    c.send_msg(b'Q', b"COPY small_dec FROM STDIN\0");
    let copy_in = c.read_msg().expect("CopyInResponse");
    assert_eq!(copy_in.tag, b'G');
    c.send_msg(b'd', b"3\t9.995\n");
    c.send_msg(b'c', b"");
    let (msgs, status) = c.read_until_ready();
    assert_eq!(status, b'I');
    let err = msgs.iter().find(|m| m.tag == b'E').expect("22003 error");
    assert!(
        parse_error_code_and_msg(&err.body).starts_with("22003:"),
        "expected 22003, got {}",
        parse_error_code_and_msg(&err.body)
    );

    // SELECT $1 inherits client-declared Parse OIDs (NUMERICOID 1700, FLOAT8OID 701) in Describe
    // and accepts scientific-notation NUMERIC text parameters (e.g. 1E-7, 4E+8).
    c.send_parse("echo_num", "SELECT $1", &[1700]);
    c.send_describe(b'S', "echo_num");
    c.send_bind("", "echo_num", &[0], &[Some(b"15.7563")], &[0]);
    c.send_execute("", 0);
    c.send_sync();
    let (msgs, status) = c.read_until_ready();
    assert_eq!(status, b'I');
    let desc = msgs.iter().find(|m| m.tag == b'T').expect("RowDescription");
    assert_eq!(parse_row_desc(&desc.body)[0].1, 1700);
    let echoed: Vec<_> = msgs
        .iter()
        .filter(|m| m.tag == b'D')
        .map(|m| parse_data_row(&m.body))
        .collect();
    assert_eq!(echoed, vec![vec![Some(b"15.7563".to_vec())]]);

    c.send_parse("echo_f8", "SELECT $1", &[701]);
    c.send_describe(b'S', "echo_f8");
    c.send_sync();
    let (msgs, status) = c.read_until_ready();
    assert_eq!(status, b'I');
    let desc = msgs.iter().find(|m| m.tag == b'T').expect("RowDescription");
    assert_eq!(parse_row_desc(&desc.body)[0].1, 701);

    let (_, status) =
        c.simple_query("CREATE TABLE sci_num (id INT PRIMARY KEY, v NUMERIC(20, 10))");
    assert_eq!(status, b'I');
    c.send_parse(
        "ins_sci",
        "INSERT INTO sci_num VALUES ($1, $2)",
        &[20, 1700],
    );
    c.send_bind("", "ins_sci", &[0, 0], &[Some(b"1"), Some(b"1E-7")], &[0]);
    c.send_execute("", 0);
    c.send_bind("", "ins_sci", &[0, 0], &[Some(b"2"), Some(b"4E+8")], &[0]);
    c.send_execute("", 0);
    c.send_sync();
    let (msgs, status) = c.read_until_ready();
    assert_eq!(status, b'I');
    assert!(msgs.iter().all(|m| m.tag != b'E'));
    let (msgs, status) = c.simple_query("SELECT id, v FROM sci_num ORDER BY id");
    assert_eq!(status, b'I');
    let sci_rows: Vec<_> = msgs
        .iter()
        .filter(|m| m.tag == b'D')
        .map(|m| parse_data_row(&m.body))
        .collect();
    assert_eq!(
        sci_rows,
        vec![
            vec![Some(b"1".to_vec()), Some(b"0.0000001000".to_vec())],
            vec![Some(b"2".to_vec()), Some(b"400000000.0000000000".to_vec())],
        ]
    );

    c.terminate();
    handle.shutdown().expect("ok");
}

#[test]
#[allow(clippy::disallowed_methods)] // wall-clock deadlines for bounded retries
fn pgwire_pre_auth_isolation_and_prepared_statement_memory_bound() {
    let db = Database::in_memory().expect("db");
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            max_connections: Some(4),
            max_pre_auth_connections: Some(2),
            connection_timeout: Some(Duration::from_secs(2)),
            ..Default::default()
        },
    )
    .expect("start");
    let addr = handle.local_addr();

    // 1. Two authenticated clients connect and hold authenticated slots (not pre-auth slots).
    let mut authed1 = ExtClient::connect_plain(addr, "postgres", None).expect("authed1");
    let mut authed2 = ExtClient::connect_plain(addr, "postgres", None).expect("authed2");

    // Two silent unauthenticated TCP connections saturate max_pre_auth_connections = 2.
    let slow1 = TcpStream::connect(addr).expect("slow1");
    let slow2 = TcpStream::connect(addr).expect("slow2");

    // A 3rd concurrent pre-auth handshake is rejected with SQLSTATE 53300 while authenticated
    // sessions keep serving queries cleanly. The server takes the two silent sockets' slots
    // when it accepts them, which a busy host can delay: retry the 3rd until it is rejected.
    let pre_auth_attempt = || -> (u8, String) {
        let mut s3 = TcpStream::connect(addr).expect("s3");
        s3.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let mut body = Vec::new();
        body.extend_from_slice(&196_608_i32.to_be_bytes());
        body.extend_from_slice(b"user\0postgres\0\0");
        let len = i32::try_from(body.len() + 4).unwrap();
        s3.write_all(&len.to_be_bytes()).unwrap();
        s3.write_all(&body).unwrap();
        s3.flush().unwrap();
        let mut hdr = [0u8; 5];
        s3.read_exact(&mut hdr).unwrap();
        let msg_len = i32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
        let mut msg_body = vec![0u8; msg_len - 4];
        s3.read_exact(&mut msg_body).unwrap();
        (hdr[0], String::from_utf8_lossy(&msg_body).into_owned())
    };
    let started = std::time::Instant::now();
    let (tag, text) = loop {
        let (tag, text) = pre_auth_attempt();
        if tag == b'E' || started.elapsed() > Duration::from_secs(30) {
            break (tag, text);
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(tag, b'E', "the 3rd pre-auth handshake was never rejected");
    assert!(text.contains("53300"), "expected 53300, got {text:?}");

    // Authenticated client 1 still works while pre-auth pool is saturated.
    let (msgs, status) = authed1.simple_query("SELECT 1");
    assert_eq!(status, b'I');
    assert!(msgs.iter().any(|m| m.tag == b'D'));

    // Closing one silent pre-auth socket frees a slot so a new client can connect cleanly.
    // The server frees the slot when it sees the close: retry until it has.
    drop(slow1);
    let started = std::time::Instant::now();
    let mut authed3 = loop {
        match ExtClient::connect_plain(addr, "postgres", None) {
            Ok(c) => break c,
            Err(e) if started.elapsed() > Duration::from_secs(30) => panic!("authed3: {e}"),
            Err(_) => std::thread::sleep(Duration::from_millis(20)),
        }
    };
    let (msgs, status) = authed3.simple_query("SELECT 2");
    assert_eq!(status, b'I');
    assert!(msgs.iter().any(|m| m.tag == b'D'));
    drop(slow2);

    // 2. Per-connection prepared-statement byte limit (4 MiB -> SQLSTATE 53200).
    let big_lit = "a".repeat(64 * 1024);
    let big_sql = format!("SELECT '{big_lit}'");
    let mut hit_53200 = false;
    for i in 0..20 {
        authed2.send_parse(&format!("big_{i}"), &big_sql, &[]);
        authed2.send_sync();
        let (msgs, status) = authed2.read_until_ready();
        assert_eq!(status, b'I');
        if let Some(err) = msgs.iter().find(|m| m.tag == b'E') {
            let text = String::from_utf8_lossy(&err.body);
            assert!(text.contains("53200"), "expected 53200, got {text:?}");
            hit_53200 = true;
            break;
        }
    }
    assert!(
        hit_53200,
        "expected per-connection prepared statement memory bound (53200)"
    );

    // DEALLOCATE ALL releases prepared-statement byte accounting so Parse succeeds again.
    let (msgs, status) = authed2.simple_query("DEALLOCATE ALL");
    assert_eq!(status, b'I');
    assert!(msgs.iter().all(|m| m.tag != b'E'));
    authed2.send_parse("small_ok", "SELECT 42", &[]);
    authed2.send_sync();
    let (msgs, status) = authed2.read_until_ready();
    assert_eq!(status, b'I');
    assert!(msgs.iter().all(|m| m.tag != b'E'));

    authed1.terminate();
    authed2.terminate();
    authed3.terminate();
    handle.shutdown().expect("ok");
}

#[test]
fn pgwire_rejects_simple_split_control_and_lexer_amplification_under_pool() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = Database::create_with(
        dir.path(),
        DatabaseConfig {
            workers: 0,
            query_memory_limit: Some(2 * 1024 * 1024),
            ..Default::default()
        },
    )
    .expect("db");
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            ..Default::default()
        },
    )
    .expect("server");
    let mut client = ExtClient::connect_plain(handle.local_addr(), "postgres", None).expect("conn");

    // 1. Overly many semicolon-separated statements in one Simple Query rejected cleanly.
    let many_stmts = "SELECT 1;".repeat(4_200);
    let (msgs, status) = client.simple_query(&many_stmts);
    assert_eq!(status, b'I');
    let err_msg = msgs
        .iter()
        .find(|m| m.tag == b'E')
        .map(|m| String::from_utf8_lossy(&m.body).into_owned())
        .expect("expected error for >4096 statements");
    assert!(
        err_msg.contains("maximum statement count"),
        "unexpected error: {err_msg}"
    );

    // 2. Oversized control command rejected before uppercasing/splitting.
    let big_ctrl = format!("BEGIN {}", "ISOLATION ".repeat(2_000));
    let (msgs, status) = client.simple_query(&big_ctrl);
    assert_eq!(status, b'I');
    let err_msg = msgs
        .iter()
        .find(|m| m.tag == b'E')
        .map(|m| String::from_utf8_lossy(&m.body).into_owned())
        .expect("expected error for oversized control command");
    assert!(
        err_msg.contains("control command exceeds maximum length"),
        "unexpected error: {err_msg}"
    );

    // 3. Adversarial token-dense SQL exceeds the 2 MiB QueryMemoryPool token ceiling cleanly
    // in both Simple Query and Extended Query Parse (SQLSTATE 53200).
    let dense_tokens = "(".repeat(100_000);
    let (msgs, status) = client.simple_query(&dense_tokens);
    assert_eq!(status, b'I');
    let err_msg = msgs
        .iter()
        .find(|m| m.tag == b'E')
        .map(|m| String::from_utf8_lossy(&m.body).into_owned())
        .expect("expected error for dense-token Simple Query");
    assert!(
        err_msg.contains("53200"),
        "expected SQLSTATE 53200 for dense-token Simple Query, got {err_msg}"
    );

    client.send_parse("dense_p", &dense_tokens, &[]);
    client.send_sync();
    let (msgs, status) = client.read_until_ready();
    assert_eq!(status, b'I');
    let err_msg = msgs
        .iter()
        .find(|m| m.tag == b'E')
        .map(|m| String::from_utf8_lossy(&m.body).into_owned())
        .expect("expected error for dense-token Extended Parse");
    assert!(
        err_msg.contains("53200"),
        "expected SQLSTATE 53200 for dense-token Extended Parse, got {err_msg}"
    );

    // 4. Legitimate 200 KiB string literal (only 2 tokens) under the same 2 MiB pool succeeds.
    let big_valid = format!("SELECT '{}'", "a".repeat(200 * 1024));
    let (msgs, status) = client.simple_query(&big_valid);
    assert_eq!(status, b'I');
    assert!(
        msgs.iter().all(|m| m.tag != b'E'),
        "legitimate 200 KiB literal should succeed under 2 MiB pool: {msgs:?}"
    );
    assert!(msgs.iter().any(|m| m.tag == b'D'));

    client.terminate();
    handle.shutdown().expect("shutdown");

    // 5. CLI rejects missing values for --password and --password-file with exit code 2.
    let bin = std::env::var("NEXTEST_BIN_EXE_rizzdb-server")
        .or_else(|_| std::env::var("CARGO_BIN_EXE_rizzdb-server"))
        .unwrap_or_else(|_| env!("CARGO_BIN_EXE_rizzdb-server").to_string());
    for flag in ["--password", "--password-file"] {
        let out = std::process::Command::new(&bin)
            .arg(flag)
            .output()
            .expect("spawn rizzdb-server");
        assert_eq!(
            out.status.code(),
            Some(2),
            "expected exit code 2 for dangling {flag}, got {:?}",
            out.status
        );
    }
}

#[test]
#[allow(clippy::disallowed_methods)] // wall-clock deadlines for bounded retries
fn pgwire_prepared_statements_share_global_query_memory_pool_and_meter_select_ast() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = Database::create_with(
        dir.path(),
        DatabaseConfig {
            workers: 0,
            query_memory_limit: Some(1024 * 1024),
            ..Default::default()
        },
    )
    .expect("db");
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            ..Default::default()
        },
    )
    .expect("server");
    let addr = handle.local_addr();
    let mut c1 = ExtClient::connect_plain(addr, "postgres", None).expect("c1");
    let mut c2 = ExtClient::connect_plain(addr, "postgres", None).expect("c2");

    // 1. Compact `SELECT 1 UNION ALL VALUES (1),(2),...` expands to thousands of `SelectStmt` AST
    // nodes and must be metered by `PreparedSql::estimated_ast_bytes()` and rejected under 1 MiB.
    let mut union_values = String::from("SELECT 1 UNION ALL VALUES ");
    for i in 0..2_000 {
        if i > 0 {
            union_values.push(',');
        }
        union_values.push_str("(1)");
    }
    c1.send_parse("ast_bomb", &union_values, &[]);
    c1.send_sync();
    let (msgs, status) = c1.read_until_ready();
    assert_eq!(status, b'I');
    let err_msg = msgs
        .iter()
        .find(|m| m.tag == b'E')
        .map(|m| String::from_utf8_lossy(&m.body).into_owned())
        .expect("expected 53200 for UNION ALL VALUES AST expansion under 1 MiB pool");
    assert!(
        err_msg.contains("53200"),
        "expected SQLSTATE 53200, got {err_msg}"
    );

    // 2. Prepared statements across multiple connections share the budget-scaled global session
    //    pool (`512 KiB` global, `128 KiB` per connection under a 1 MiB query pool). Fill ~104 KiB
    //    on each of 4 connections (~416 KiB total); a 5th connection requesting ~120 KiB must fail
    //    with SQLSTATE 53200 and succeed once one holder disconnects.
    let lit_13k = format!("SELECT '{}'", "x".repeat(13 * 1024));
    let mut holders = vec![c1];
    for _ in 0..3 {
        holders.push(ExtClient::connect_plain(addr, "postgres", None).expect("holder"));
    }
    for (idx, h) in holders.iter_mut().enumerate() {
        h.send_parse(&format!("hold_{idx}"), &lit_13k, &[]);
        h.send_sync();
        let (msgs, status) = h.read_until_ready();
        assert_eq!(status, b'I');
        assert!(
            msgs.iter().all(|m| m.tag != b'E'),
            "hold_{idx} should fit within per-conn and global session pool: {msgs:?}"
        );
    }

    let lit_15k = format!("SELECT '{}'", "y".repeat(15 * 1024));
    c2.send_parse("overflow_c2", &lit_15k, &[]);
    c2.send_sync();
    let (msgs, status) = c2.read_until_ready();
    assert_eq!(status, b'I');
    let err_msg = msgs
        .iter()
        .find(|m| m.tag == b'E')
        .map(|m| String::from_utf8_lossy(&m.body).into_owned())
        .expect("expected 53200 when concurrent prepared statements exceed global session pool");
    assert!(
        err_msg.contains("53200"),
        "expected SQLSTATE 53200 across connections, got {err_msg}"
    );

    // Disconnecting a holder releases its StoredStatement reservation so c2 can parse the query.
    // The server releases them when it sees the close, which a busy host can delay: retry.
    holders.remove(0).terminate();
    let started = std::time::Instant::now();
    let (msgs, status) = loop {
        c2.send_parse("now_fits_c2", &lit_15k, &[]);
        c2.send_sync();
        let (msgs, status) = c2.read_until_ready();
        if msgs.iter().all(|m| m.tag != b'E') || started.elapsed() > Duration::from_secs(30) {
            break (msgs, status);
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(status, b'I');
    assert!(
        msgs.iter().all(|m| m.tag != b'E'),
        "c2 Parse must succeed after holder disconnects and releases pool bytes: {msgs:?}"
    );
    for h in holders {
        h.terminate();
    }

    // 3. Parser rejects duplicate LIMIT / OFFSET and VALUES tuples wider than MAX_COLUMNS (1600).
    for bad_sql in [
        "SELECT 1 LIMIT 1 LIMIT 2".to_owned(),
        "SELECT 1 OFFSET 1 OFFSET 2".to_owned(),
        format!(
            "VALUES ({})",
            std::iter::repeat_n("1", 1_601)
                .collect::<Vec<_>>()
                .join(",")
        ),
    ] {
        let (msgs, status) = c2.simple_query(&bad_sql);
        assert_eq!(status, b'I');
        assert!(
            msgs.iter().any(|m| m.tag == b'E'),
            "expected parser error for {bad_sql:.60}"
        );
    }

    c2.terminate();
    handle.shutdown().expect("shutdown");
}

#[cfg(feature = "tls")]
#[test]
#[allow(clippy::disallowed_methods)]
fn tls_slow_drip_handshake_and_post_handshake_records_obey_auth_timeout_and_shutdown() {
    let dir = tempfile::tempdir().expect("tempdir");
    let ca_key = dir.path().join("ca.key");
    let ca_cert = dir.path().join("ca.crt");
    let srv_key = dir.path().join("srv.key");
    let srv_csr = dir.path().join("srv.csr");
    let srv_cert = dir.path().join("srv.crt");
    let ext_file = dir.path().join("ext.cnf");
    std::fs::write(
        &ext_file,
        "basicConstraints=CA:FALSE\nsubjectAltName=DNS:localhost,IP:127.0.0.1\n",
    )
    .expect("write ext");
    let run_openssl = |args: &[&str]| {
        let st = std::process::Command::new("openssl")
            .args(args)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .expect("run openssl");
        assert!(st.success(), "openssl {args:?} failed");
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

    let cert_pem = std::fs::read(&ca_cert).expect("read ca cert");
    let tls = TlsConfig::from_pem_files(&srv_cert, &srv_key, true).expect("tls config");
    let db = Database::in_memory().expect("db");
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            tls: Some(tls),
            connection_timeout: Some(Duration::from_millis(250)),
            ..Default::default()
        },
    )
    .expect("server start");
    let addr = handle.local_addr();

    // Helper: send PG SSLRequest and assert server replies 'S'.
    let start_ssl_tcp = || -> TcpStream {
        let mut tcp = TcpStream::connect(addr).expect("connect");
        tcp.set_nodelay(true).expect("nodelay");
        tcp.set_read_timeout(Some(Duration::from_secs(2)))
            .expect("read timeout");
        tcp.set_write_timeout(Some(Duration::from_secs(2)))
            .expect("write timeout");
        let mut req = Vec::with_capacity(8);
        req.extend_from_slice(&8_i32.to_be_bytes());
        req.extend_from_slice(&80_877_103_i32.to_be_bytes());
        tcp.write_all(&req).expect("write sslreq");
        let mut reply = [0u8; 1];
        tcp.read_exact(&mut reply).expect("read ssl reply");
        assert_eq!(reply[0], b'S');
        tcp
    };

    // 1. Slow-drip fragmented ClientHello (1 byte every 25 ms < 100 ms SO_RCVTIMEO tick)
    //    must still expire promptly at connection_timeout (250 ms) instead of looping forever.
    {
        let mut tcp = start_ssl_tcp();
        let started = std::time::Instant::now();
        // Valid TLS record header (Handshake, TLS 1.0 record version, 200-byte payload)
        // followed by slow-dripped payload bytes.
        let mut probe = vec![0x16u8, 0x03, 0x01, 0x00, 0xC8];
        probe.resize(5 + 200, 0x01);
        let mut closed = false;
        for &b in &probe {
            if tcp.write_all(&[b]).is_err() {
                closed = true;
                break;
            }
            let _ = tcp.set_nonblocking(true);
            let mut rbuf = [0u8; 64];
            match tcp.read(&mut rbuf) {
                Ok(0) => {
                    closed = true;
                    break;
                }
                Err(e) if e.kind() != std::io::ErrorKind::WouldBlock => {
                    closed = true;
                    break;
                }
                _ => {}
            }
            let _ = tcp.set_nonblocking(false);
            if started.elapsed() > Duration::from_secs(2) {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(
            closed,
            "slow-drip TLS ClientHello did not time out within 2s (elapsed={:?})",
            started.elapsed()
        );
    }

    // 2. Post-handshake slow-drip encrypted TLS 1.3 record (1 byte every 25 ms, producing 0
    //    plaintext bytes per read_tls) must still expire at connection_timeout (250 ms).
    {
        let tcp = start_ssl_tcp();
        let mut roots = RootCertStore::empty();
        for cert in CertificateDer::pem_slice_iter(&cert_pem) {
            roots.add(cert.expect("cert")).expect("add root");
        }
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let tls_cfg = Arc::new(
            ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .expect("versions")
                .with_root_certificates(roots)
                .with_no_client_auth(),
        );
        let server_name = ServerName::try_from("localhost".to_owned()).expect("sni");
        let conn = ClientConnection::new(tls_cfg, server_name).expect("client conn");
        let mut tls = StreamOwned::new(conn, tcp);
        while tls.conn.is_handshaking() {
            tls.conn.complete_io(&mut tls.sock).expect("handshake");
        }
        // Handshake done; now drip an incomplete TLS 1.3 ApplicationData record 1 byte every 25 ms
        // directly on the raw TCP socket without sending a PostgreSQL StartupMessage.
        let mut raw_tcp = tls.sock;
        let started = std::time::Instant::now();
        let mut fragment = vec![0x17u8, 0x03, 0x03, 0x00, 0xC8];
        fragment.resize(5 + 200, 0x42);
        let mut closed = false;
        for &b in &fragment {
            if raw_tcp.write_all(&[b]).is_err() {
                closed = true;
                break;
            }
            let _ = raw_tcp.set_nonblocking(true);
            let mut rbuf = [0u8; 64];
            match raw_tcp.read(&mut rbuf) {
                Ok(0) => {
                    closed = true;
                    break;
                }
                Err(e) if e.kind() != std::io::ErrorKind::WouldBlock => {
                    closed = true;
                    break;
                }
                _ => {}
            }
            let _ = raw_tcp.set_nonblocking(false);
            if started.elapsed() > Duration::from_secs(2) {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(
            closed,
            "post-handshake TLS fragmented record did not hit auth_timeout within 2s (elapsed={:?})",
            started.elapsed()
        );
    }

    // 3. ServerHandle::shutdown() completes promptly even while a slow-drip TLS handshake is active.
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let drip_thread = std::thread::spawn(move || {
        let mut tcp = TcpStream::connect(addr).expect("connect");
        let mut req = Vec::with_capacity(8);
        req.extend_from_slice(&8_i32.to_be_bytes());
        req.extend_from_slice(&80_877_103_i32.to_be_bytes());
        let _ = tcp.write_all(&req);
        let mut reply = [0u8; 1];
        if tcp.read_exact(&mut reply).is_ok() {
            let _ = tcp.write_all(&[0x16, 0x03, 0x01, 0x10, 0x00]);
            while !stop_bg.load(std::sync::atomic::Ordering::Acquire) {
                if tcp.write_all(&[0x01]).is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    });
    std::thread::sleep(Duration::from_millis(60));
    let shut_start = std::time::Instant::now();
    handle.shutdown().expect("shutdown");
    let shut_elapsed = shut_start.elapsed();
    stop.store(true, std::sync::atomic::Ordering::Release);
    let _ = drip_thread.join();
    assert!(
        shut_elapsed < Duration::from_secs(2),
        "shutdown hung during active slow-drip TLS handshake ({shut_elapsed:?})"
    );
}

#[test]
#[allow(clippy::disallowed_methods)]
fn create_table_column_and_constraint_caps_and_linear_unique_naming() {
    let db = Database::in_memory().expect("db");
    let mut conn = db.connect();

    // 1. > MAX_COLUMNS (1,601 and 66,000 columns) rejected cleanly in milliseconds with zero panic.
    for n_cols in [1_601usize, 66_000usize] {
        let mut sql = String::from("CREATE TABLE too_wide (");
        for i in 0..n_cols {
            if i > 0 {
                sql.push(',');
            }
            use std::fmt::Write as _;
            let _ = write!(sql, "c{i} INT");
        }
        sql.push(')');
        let started = std::time::Instant::now();
        let err = conn.execute(&sql).unwrap_err();
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "CREATE TABLE with {n_cols} columns took {:?}",
            started.elapsed()
        );
        assert!(
            matches!(
                err,
                rizzdb_core::Error::InvalidQuery { .. } | rizzdb_core::Error::InvalidSchema { .. }
            ),
            "unexpected error for {n_cols} columns: {err:?}"
        );
    }

    // 2. > MAX_TABLE_CONSTRAINTS (1,601 repeated UNIQUE clauses) rejected cleanly in milliseconds.
    {
        let mut sql = String::from("CREATE TABLE too_many_uniques (a BIGINT");
        for _ in 0..1_601 {
            sql.push_str(" UNIQUE");
        }
        sql.push(')');
        let started = std::time::Instant::now();
        let err = conn.execute(&sql).unwrap_err();
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "1601 UNIQUE clauses took {:?}",
            started.elapsed()
        );
        assert!(matches!(err, rizzdb_core::Error::InvalidQuery { .. }));
    }

    // 3. Moderate batch of repeated unnamed UNIQUE clauses (200) resolves in O(K) milliseconds
    //    with distinct auto-generated names and enforces uniqueness cleanly.
    {
        let mut sql = String::from("CREATE TABLE many_uniques (a BIGINT");
        for _ in 0..200 {
            sql.push_str(" UNIQUE");
        }
        sql.push(')');
        let started = std::time::Instant::now();
        conn.execute(&sql).expect("200 unnamed UNIQUEs");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "200 unnamed UNIQUEs took {:?}",
            started.elapsed()
        );
        conn.execute("INSERT INTO many_uniques VALUES (1)")
            .expect("insert 1");
        assert!(conn.execute("INSERT INTO many_uniques VALUES (1)").is_err());
    }
}

#[test]
#[allow(clippy::disallowed_methods)]
fn materialized_result_holds_pool_during_slow_read_and_statement_timeout_aborts_wire_write() {
    use std::io::Read as _;

    let seed_big_res = |db: &Database| {
        db.execute("CREATE TABLE big_res (id BIGINT PRIMARY KEY, tag BIGINT, pad TEXT)")
            .expect("create big_res");
        let pad = rizzdb_core::Value::text(&"a".repeat(8 * 1024));
        db.bulk_load(
            "big_res",
            (0..200_i64).map(|i| {
                vec![
                    rizzdb_core::Value::Int64(i),
                    rizzdb_core::Value::Int64(0),
                    pad.clone(),
                ]
            }),
        )
        .expect("bulk_load big_res");
    };

    // 24 MiB shared pool; one ~16 MiB materialized ResultSet exceeds loopback TCP buffers so the
    // server stalls mid-write while retaining its pool reservation, causing a 2nd concurrent
    // connection running the same query to fail with SQLSTATE 53200.
    let db = Database::in_memory_with(DatabaseConfig {
        workers: 0,
        query_memory_limit: Some(24 * 1024 * 1024),
        ..DatabaseConfig::embedded()
    })
    .expect("db");
    seed_big_res(&db);
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            max_connections: Some(8),
            ..Default::default()
        },
    )
    .expect("server");
    let addr = handle.local_addr();

    // 1. Non-suspended Extended Query `Execute(max_rows = i32::MAX)` inside a dirty transaction
    //    materializes ~16 MiB in `PortalResult::Rows` (whereas a clean read-only `SELECT` streams
    //    chunked wide projections via `StreamingPortal` + `MeteredBatchBuilder`) and stalls
    //    mid-write while client 1 pauses reading. The shared QueryMemoryPool must stay charged,
    //    rejecting a 2nd concurrent materialized query with SQLSTATE 53200.
    let mut c1 = ExtClient::connect_plain(addr, "postgres", None).expect("c1");
    let (_, _) = c1.simple_query("CREATE TABLE dirty_c1 (k INT PRIMARY KEY)");
    let (_, _) = c1.simple_query("CREATE TABLE dirty_c2 (k INT PRIMARY KEY)");
    let (_, st) = c1.simple_query("BEGIN");
    assert_eq!(st, b'T');
    let (m, _) = c1.simple_query("INSERT INTO dirty_c1 VALUES (1)");
    assert!(m.iter().all(|x| x.tag != b'E'), "{m:?}");
    c1.send_parse("q1", "SELECT id, REPEAT(pad, 10) FROM big_res", &[]);
    c1.send_bind("p1", "q1", &[], &[], &[]);
    c1.send_execute("p1", i32::MAX);
    c1.send_sync();

    let wait_start = std::time::Instant::now();
    while handle.database_metrics().query_memory_used_bytes < 12 * 1024 * 1024 {
        assert!(
            wait_start.elapsed() < Duration::from_secs(3),
            "expected stalled non-suspended Execute to hold QueryMemoryPool reservation, used={}",
            handle.database_metrics().query_memory_used_bytes
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    let mut c2 = ExtClient::connect_plain(addr, "postgres", None).expect("c2");
    let (_, st2) = c2.simple_query("BEGIN");
    assert_eq!(st2, b'T');
    let (m2, _) = c2.simple_query("INSERT INTO dirty_c2 VALUES (1)");
    assert!(m2.iter().all(|x| x.tag != b'E'), "{m2:?}");
    c2.send_parse("q2", "SELECT id, REPEAT(pad, 10) FROM big_res", &[]);
    c2.send_bind("p2", "q2", &[], &[], &[]);
    c2.send_execute("p2", i32::MAX);
    c2.send_sync();
    let (msgs2, _) = c2.read_until_ready();
    let err2 = msgs2
        .iter()
        .find(|m| m.tag == b'E')
        .map(|m| parse_error_code_and_msg(&m.body))
        .expect("2nd concurrent materialized query must fail 53200 while 1st holds pool");
    assert!(err2.contains("53200"), "expected 53200, got {err2}");
    c2.terminate();

    // Drain c1 and verify reservation returns cleanly to 0.
    let (msgs1, status1) = c1.read_until_ready();
    assert_eq!(status1, b'T');
    assert!(msgs1.iter().all(|m| m.tag != b'E'), "{msgs1:?}");
    let (_, st_rb) = c1.simple_query("ROLLBACK");
    assert_eq!(st_rb, b'I');
    c1.terminate();

    let drain_start = std::time::Instant::now();
    while handle.database_metrics().query_memory_used_bytes != 0 {
        assert!(
            drain_start.elapsed() < Duration::from_secs(2),
            "expected pool used_bytes to return to 0 after c1 drained, got {}",
            handle.database_metrics().query_memory_used_bytes
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    handle.shutdown().expect("shutdown");

    // 2. `ServerConfig::statement_timeout = 80ms` must abort BOTH materialized
    //    (`UPDATE ... RETURNING`) and streaming (`SELECT`) wire writes when a client stalls
    //    reading, well before the 30s socket write_timeout.
    let db2 = Database::in_memory().expect("db2");
    seed_big_res(&db2);
    let handle2 = Server::start(
        db2,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            max_connections: Some(4),
            statement_timeout: Some(Duration::from_millis(80)),
            ..Default::default()
        },
    )
    .expect("server2");
    let addr2 = handle2.local_addr();

    for (label, sql) in [
        (
            "materialized_returning",
            "UPDATE big_res SET tag = 1 RETURNING id, REPEAT(pad, 10)",
        ),
        (
            "streaming_select",
            "SELECT id, REPEAT(pad, 10) FROM big_res",
        ),
    ] {
        let mut slow = ExtClient::connect_plain(addr2, "postgres", None).expect(label);
        let mut qbody = sql.as_bytes().to_vec();
        qbody.push(0);
        slow.send_msg(b'Q', &qbody);
        slow.flush();

        // Pause reading until after the 80ms statement_timeout elapses so the server hits the
        // statement deadline mid-write and closes the connection rather than hanging 30s. On a
        // busy host the deadline can pass before the first row is written instead; the
        // statement then ends with SQLSTATE 57014 on an open connection, which is as bounded.
        std::thread::sleep(Duration::from_millis(120));
        slow.stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut ended = None;
        let mut tail: Vec<u8> = Vec::new();
        let mut sink = [0u8; 64 * 1024];
        while ended.is_none() {
            match slow.stream.read(&mut sink) {
                Ok(0) => ended = Some("closed"),
                Ok(n) => {
                    tail.extend_from_slice(&sink[..n]);
                    if tail.windows(7).any(|w| w == b"C57014\0") {
                        ended = Some("57014");
                    }
                    let keep = tail.len().saturating_sub(16);
                    tail.drain(..keep);
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    panic!(
                        "{label}: neither closed nor 57014 within 10 s of the 80 ms statement_timeout"
                    );
                }
                Err(_) => ended = Some("closed"),
            }
        }
    }

    handle2.shutdown().expect("shutdown2");
}

/// A portal executed after DDL on its own connection changed the shape it described fails with
/// SQLSTATE 0A000 instead of sending rows its RowDescription does not describe, on the streaming
/// (`max_rows = 0`) and the materialized (`max_rows > 0`) paths; an undescribed portal runs.
#[test]
fn a_described_portal_fails_when_ddl_changed_its_shape() {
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
    for max_rows in [0, 1] {
        for sql in [
            "DROP TABLE IF EXISTS sc4",
            "CREATE TABLE sc4 (id INT PRIMARY KEY, v TEXT, w TEXT)",
            "INSERT INTO sc4 VALUES (1, 'a', 'b')",
            "BEGIN",
        ] {
            c.simple_query(sql);
        }
        let stmt_name = format!("s_{max_rows}");
        c.send_parse(&stmt_name, "SELECT * FROM sc4", &[]);
        c.send_bind("p", &stmt_name, &[], &[], &[1]);
        c.send_describe(b'P', "p");
        c.send_bind("q", &stmt_name, &[], &[], &[1]);
        c.send_sync();
        let (msgs, _) = c.read_until_ready();
        assert!(msgs.iter().any(|m| m.tag == b'T'), "RowDescription");
        c.simple_query("ALTER TABLE sc4 DROP COLUMN v");
        c.simple_query("ALTER TABLE sc4 ADD COLUMN v INT");
        c.send_execute("p", max_rows);
        c.send_sync();
        let (msgs, _) = c.read_until_ready();
        assert!(
            !msgs.iter().any(|m| m.tag == b'D'),
            "max_rows={max_rows}: no DataRow"
        );
        let err = msgs.iter().find(|m| m.tag == b'E').expect("ErrorResponse");
        assert!(
            err.body.windows(6).any(|w| w == b"C0A000"),
            "max_rows={max_rows}: {:?}",
            String::from_utf8_lossy(&err.body)
        );
        c.simple_query("ROLLBACK");
    }
    // A numeric's precision and scale travel with its values: a described portal whose rows
    // carry another numeric typmod than the description still runs.
    c.send_parse("n", "SELECT $1::numeric", &[1700]);
    c.send_bind("np", "n", &[0], &[Some(b"15.7563".as_slice())], &[1]);
    c.send_describe(b'P', "np");
    c.send_execute("np", 0);
    c.send_sync();
    let (msgs, _) = c.read_until_ready();
    assert!(
        !msgs.iter().any(|m| m.tag == b'E'),
        "numeric portal: {:?}",
        msgs.iter()
            .filter(|m| m.tag == b'E')
            .map(|m| String::from_utf8_lossy(&m.body).into_owned())
            .collect::<Vec<_>>()
    );
    assert!(
        msgs.iter().any(|m| m.tag == b'D'),
        "numeric portal: DataRow"
    );
    // Without a Describe the client takes no shape from the portal, so it runs.
    c.simple_query("BEGIN");
    c.send_parse("s2", "SELECT * FROM sc4", &[]);
    c.send_bind("r", "s2", &[], &[], &[]);
    c.send_sync();
    c.read_until_ready();
    c.simple_query("ALTER TABLE sc4 ADD COLUMN z INT");
    c.send_execute("r", 0);
    c.send_sync();
    let (msgs, _) = c.read_until_ready();
    assert!(msgs.iter().any(|m| m.tag == b'D'));
    c.simple_query("COMMIT");
}

#[test]
fn pgwire_extended_protocol_edge_cases_match_postgresql() {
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
    c.simple_query("CREATE TABLE ext_t (id INT PRIMARY KEY, v TEXT)");

    let assert_err_code = |msgs: &[WireMsg], code: &str, ctx: &str| {
        let err = msgs
            .iter()
            .find(|m| m.tag == b'E')
            .unwrap_or_else(|| panic!("{ctx}: expected ErrorResponse, got {msgs:?}"));
        let needle = format!("C{code}");
        assert!(
            err.body
                .windows(needle.len())
                .any(|w| w == needle.as_bytes()),
            "{ctx}: expected SQLSTATE {code}, got {:?}",
            String::from_utf8_lossy(&err.body)
        );
    };

    // 1. Re-Execute of a completed streaming SELECT portal returns SELECT 0 and keeps txn valid.
    c.simple_query("BEGIN");
    c.send_parse("", "SELECT 1", &[]);
    c.send_bind("", "", &[], &[], &[]);
    c.send_execute("", 0);
    c.send_execute("", 0);
    c.send_describe(b'P', "");
    c.send_sync();
    let (msgs, status) = c.read_until_ready();
    assert_eq!(status, b'T', "transaction must stay valid after re-Execute");
    assert!(
        !msgs.iter().any(|m| m.tag == b'E'),
        "unexpected error: {msgs:?}"
    );
    let tags: Vec<String> = msgs
        .iter()
        .filter(|m| m.tag == b'C')
        .map(|m| {
            String::from_utf8_lossy(&m.body)
                .trim_end_matches('\0')
                .to_owned()
        })
        .collect();
    assert_eq!(tags, vec!["SELECT 1", "SELECT 0"]);
    assert!(
        msgs.iter().any(|m| m.tag == b'T'),
        "Describe on completed portal must return RowDescription"
    );
    c.simple_query("COMMIT");

    // 2. Exact-boundary Execute(1) on 1-row SELECT returns PortalSuspended without premature
    //    peek (PostgreSQL PortalRunSelect), then SELECT 0 on EOF, then SELECT 0 on re-Execute.
    c.send_parse("", "SELECT 1", &[]);
    c.send_bind("", "", &[], &[], &[]);
    c.send_execute("", 1);
    c.send_execute("", 1);
    c.send_execute("", 1);
    c.send_sync();
    let (msgs, status) = c.read_until_ready();
    assert_eq!(status, b'I');
    assert!(!msgs.iter().any(|m| m.tag == b'E'));
    assert_eq!(msgs.iter().filter(|m| m.tag == b'D').count(), 1);
    assert_eq!(msgs.iter().filter(|m| m.tag == b's').count(), 1);
    let tags: Vec<String> = msgs
        .iter()
        .filter(|m| m.tag == b'C')
        .map(|m| {
            String::from_utf8_lossy(&m.body)
                .trim_end_matches('\0')
                .to_owned()
        })
        .collect();
    assert_eq!(tags, vec!["SELECT 0", "SELECT 0"]);

    // 3. Re-Execute of a completed non-query command portal fails with 55000.
    c.send_parse("", "INSERT INTO ext_t VALUES (1, 'a')", &[]);
    c.send_bind("", "", &[], &[], &[]);
    c.send_execute("", 0);
    c.send_execute("", 0);
    c.send_sync();
    let (msgs, _) = c.read_until_ready();
    assert_err_code(&msgs, "55000", "re-Execute completed INSERT");

    // 4. Re-Parse of an existing named statement fails with 42P05.
    c.send_parse("dup_stmt", "SELECT 1", &[]);
    c.send_parse("dup_stmt", "SELECT 2", &[]);
    c.send_sync();
    let (msgs, _) = c.read_until_ready();
    assert_err_code(&msgs, "42P05", "re-Parse named statement");

    // 5. Re-Bind of an existing named portal fails with 42P03.
    c.simple_query("BEGIN");
    c.send_bind("dup_p", "dup_stmt", &[], &[], &[]);
    c.send_bind("dup_p", "dup_stmt", &[], &[], &[]);
    c.send_sync();
    let (msgs, _) = c.read_until_ready();
    assert_err_code(&msgs, "42P03", "re-Bind named portal");
    c.simple_query("ROLLBACK");

    // 6. Bind with extra parameters fails with 08P01.
    c.send_parse("", "SELECT 1", &[]);
    c.send_bind("", "", &[], &[Some(b"42")], &[]);
    c.send_sync();
    let (msgs, _) = c.read_until_ready();
    assert_err_code(&msgs, "08P01", "Bind extra parameters");

    // 7. Bind with invalid result format code fails with 22023.
    c.send_parse("", "SELECT 1", &[]);
    c.send_bind("", "", &[], &[], &[2]);
    c.send_sync();
    let (msgs, _) = c.read_until_ready();
    assert_err_code(&msgs, "22023", "Bind invalid result format code");

    // 8. Bind with invalid param format code fails with 22023.
    c.send_parse("", "SELECT $1::int", &[23]);
    c.send_bind("", "", &[2], &[Some(b"1")], &[]);
    c.send_sync();
    let (msgs, _) = c.read_until_ready();
    assert_err_code(&msgs, "22023", "Bind invalid param format code");

    // 9. Bind with mismatched result format count fails with 08P01.
    c.send_parse("", "SELECT 1", &[]);
    c.send_bind("", "", &[], &[], &[0, 0]);
    c.send_sync();
    let (msgs, _) = c.read_until_ready();
    assert_err_code(&msgs, "08P01", "Bind mismatched result format count");

    // 10. Sync sent during extended-protocol COPY FROM STDIN is ignored until CopyDone.
    c.send_parse("", "COPY ext_t FROM STDIN", &[]);
    c.send_bind("", "", &[], &[], &[]);
    c.send_execute("", 0);
    c.send_sync();
    let mut got_copy_in = false;
    while !got_copy_in {
        let m = c.read_msg().expect("copy in response");
        assert_ne!(
            m.tag,
            b'E',
            "COPY must not fail on Sync: {:?}",
            String::from_utf8_lossy(&m.body)
        );
        if m.tag == b'G' {
            got_copy_in = true;
        }
    }
    c.send_msg(b'd', b"10\thello\n11\tworld\n");
    c.send_msg(b'c', &[]);
    c.send_sync();
    let (msgs, status) = c.read_until_ready();
    assert_eq!(status, b'I');
    assert!(!msgs.iter().any(|m| m.tag == b'E'), "COPY failed: {msgs:?}");
    assert!(
        msgs.iter()
            .any(|m| m.tag == b'C' && m.body.starts_with(b"COPY 2"))
    );
    handle.shutdown().expect("shutdown");
}

#[test]
fn streaming_statement_timeout_and_cancel_return_57014_and_keep_connection_usable() {
    // 1. Active reader hitting statement_timeout during streaming Simple and Extended SELECT.
    let db = Database::in_memory().expect("db");
    db.execute("CREATE TABLE h (id BIGINT PRIMARY KEY, pad TEXT)")
        .expect("create h");
    let pad = rizzdb_core::Value::text(&"x".repeat(64));
    db.bulk_load(
        "h",
        (0..2_000_i64).map(|i| vec![rizzdb_core::Value::Int64(i), pad.clone()]),
    )
    .expect("bulk_load");
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            statement_timeout: Some(Duration::from_millis(200)),
            ..Default::default()
        },
    )
    .expect("server");
    let mut c = ExtClient::connect_plain(handle.local_addr(), "app", None).expect("connect");

    let drain_expect_57014 = |client: &mut ExtClient, label: &str| {
        let mut saw_row = false;
        let mut saw_57014 = false;
        loop {
            let msg = client
                .read_msg()
                .unwrap_or_else(|e| panic!("{label}: connection closed unexpectedly: {e}"));
            match msg.tag {
                b'D' => saw_row = true,
                b'E' => {
                    let text = String::from_utf8_lossy(&msg.body);
                    assert!(
                        msg.body.windows(6).any(|w| w == b"C57014"),
                        "{label}: expected 57014, got {text:?}"
                    );
                    saw_57014 = true;
                }
                b'Z' => break,
                _ => {}
            }
        }
        assert!(
            saw_row,
            "{label}: expected at least one streamed DataRow before timeout"
        );
        assert!(saw_57014, "{label}: expected 57014 ErrorResponse");
    };

    // Simple Query streaming timeout -> 57014, connection stays usable.
    c.send_msg(b'Q', b"SELECT * FROM h a, h b\0");
    drain_expect_57014(&mut c, "simple streaming timeout");
    let (msgs, status) = c.simple_query("SELECT 42");
    assert_eq!(status, b'I');
    assert!(!msgs.iter().any(|m| m.tag == b'E'));
    assert!(msgs.iter().any(|m| m.tag == b'D'));

    // Extended Query unbounded Execute streaming timeout -> 57014, connection stays usable.
    c.send_parse("", "SELECT * FROM h a, h b", &[]);
    c.send_bind("", "", &[], &[], &[]);
    c.send_execute("", 0);
    c.send_sync();
    drain_expect_57014(&mut c, "extended streaming timeout");
    let (msgs, status) = c.simple_query("SELECT 43");
    assert_eq!(status, b'I');
    assert!(!msgs.iter().any(|m| m.tag == b'E'));
    assert!(msgs.iter().any(|m| m.tag == b'D'));
    handle.shutdown().expect("shutdown");

    // 2. Active reader cancelled via CancelRequest during streaming -> 57014, connection stays usable.
    let db2 = Database::in_memory().expect("db2");
    db2.execute("CREATE TABLE h (id BIGINT PRIMARY KEY, pad TEXT)")
        .expect("create h");
    db2.bulk_load(
        "h",
        (0..2_000_i64).map(|i| vec![rizzdb_core::Value::Int64(i), pad.clone()]),
    )
    .expect("bulk_load");
    let handle2 = Server::start(
        db2,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            ..Default::default()
        },
    )
    .expect("server2");
    let addr2 = handle2.local_addr();
    let mut c2 = ExtClient::connect_plain(addr2, "app", None).expect("connect2");
    let (pid, key) = c2.backend_key.expect("backend_key");
    c2.send_msg(b'Q', b"SELECT * FROM h a, h b\0");
    let mut rows_seen = 0usize;
    let mut cancel_sent = false;
    let mut saw_57014 = false;
    loop {
        let msg = c2
            .read_msg()
            .expect("connection must stay open after streaming CancelRequest");
        match msg.tag {
            b'D' => {
                rows_seen += 1;
                if rows_seen == 200 && !cancel_sent {
                    cancel_sent = true;
                    let mut cancel = TcpStream::connect(addr2).expect("cancel connect");
                    let mut pkt = Vec::with_capacity(16);
                    pkt.extend_from_slice(&16u32.to_be_bytes());
                    pkt.extend_from_slice(&80_877_102u32.to_be_bytes());
                    pkt.extend_from_slice(&pid.to_be_bytes());
                    pkt.extend_from_slice(&key.to_be_bytes());
                    cancel.write_all(&pkt).expect("send cancel");
                }
            }
            b'E' => {
                assert!(
                    msg.body.windows(6).any(|w| w == b"C57014"),
                    "expected 57014 on CancelRequest, got {:?}",
                    String::from_utf8_lossy(&msg.body)
                );
                saw_57014 = true;
            }
            b'Z' => break,
            _ => {}
        }
    }
    assert!(
        cancel_sent,
        "expected 200 streamed rows before CancelRequest"
    );
    assert!(saw_57014, "expected 57014 after CancelRequest");
    let (msgs, status) = c2.simple_query("SELECT 99");
    assert_eq!(status, b'I');
    assert!(!msgs.iter().any(|m| m.tag == b'E'));
    assert!(msgs.iter().any(|m| m.tag == b'D'));
    handle2.shutdown().expect("shutdown2");
}

#[test]
fn pgwire_narrow_numeric_oids_binary_pg_typeof_and_reopen() {
    let dir = tempfile::tempdir().expect("tempdir");
    {
        let db = Database::create_with(dir.path(), DatabaseConfig::embedded()).expect("create");
        let handle = Server::start(
            db,
            ServerConfig {
                listen_addr: "127.0.0.1:0".to_owned(),
                allow_maintenance: true,
                ..Default::default()
            },
        )
        .expect("server");
        let mut c = ExtClient::connect_plain(handle.local_addr(), "app", None).expect("connect");

        let (msgs, status) = c.simple_query(
            "CREATE TABLE narrow_nums ( \
                 id SMALLINT PRIMARY KEY, \
                 i2 SMALLINT, \
                 i4 INT, \
                 i8 BIGINT, \
                 r4 REAL, \
                 r8 DOUBLE PRECISION \
             ) WITH (storage = 'column')",
        );
        assert_eq!(status, b'I');
        assert!(!msgs.iter().any(|m| m.tag == b'E'), "{msgs:?}");

        let (msgs, status) = c.simple_query(
            "INSERT INTO narrow_nums VALUES \
             (1, -32768, -2147483648, -9223372036854775808, -1.5, -2.25), \
             (2, 32767, 2147483647, 9223372036854775807, 123.5, 456.75), \
             (3, 10, 20, 30, 0.5, 1.5)",
        );
        assert_eq!(status, b'I');
        assert!(!msgs.iter().any(|m| m.tag == b'E'), "{msgs:?}");

        // Extended Parse/Describe/Bind/Execute with binary params (2B/4B/8B/4B/8B) and binary results.
        c.send_parse(
            "q_narrow",
            "SELECT id, i2, i4, i8, r4, r8 FROM narrow_nums WHERE id = $1 AND i4 = $2 AND r4 = $3",
            &[],
        );
        c.send_describe(b'S', "q_narrow");
        c.send_sync();
        let (msgs, status) = c.read_until_ready();
        assert_eq!(status, b'I');
        assert_eq!(parse_param_desc(&msgs[1].body), vec![21, 23, 700]);
        assert_eq!(
            parse_row_desc(&msgs[2].body),
            vec![
                ("id".to_owned(), 21, 0),
                ("i2".to_owned(), 21, 0),
                ("i4".to_owned(), 23, 0),
                ("i8".to_owned(), 20, 0),
                ("r4".to_owned(), 700, 0),
                ("r8".to_owned(), 701, 0),
            ]
        );

        let p1 = 2_i16.to_be_bytes();
        let p2 = 2_147_483_647_i32.to_be_bytes();
        let p3 = 123.5_f32.to_be_bytes();
        c.send_bind(
            "",
            "q_narrow",
            &[1, 1, 1],
            &[Some(&p1), Some(&p2), Some(&p3)],
            &[1],
        );
        c.send_execute("", 0);
        c.send_sync();
        let (msgs, status) = c.read_until_ready();
        assert_eq!(status, b'I');
        let data = msgs
            .iter()
            .find(|m| m.tag == b'D')
            .expect("binary data row");
        let row = parse_data_row(&data.body);
        assert_eq!(row[0].as_deref(), Some(2_i16.to_be_bytes().as_slice()));
        assert_eq!(row[1].as_deref(), Some(32767_i16.to_be_bytes().as_slice()));
        assert_eq!(
            row[2].as_deref(),
            Some(2_147_483_647_i32.to_be_bytes().as_slice())
        );
        assert_eq!(
            row[3].as_deref(),
            Some(9_223_372_036_854_775_807_i64.to_be_bytes().as_slice())
        );
        assert_eq!(row[4].as_deref(), Some(123.5_f32.to_be_bytes().as_slice()));
        assert_eq!(row[5].as_deref(), Some(456.75_f64.to_be_bytes().as_slice()));

        // pg_typeof(1/0) must evaluate its argument and raise 22012.
        let (msgs, status) = c.simple_query("SELECT pg_typeof(1 / 0)");
        assert_eq!(status, b'I');
        let err = msgs.iter().find(|m| m.tag == b'E').expect("22012 error");
        assert!(err.body.windows(6).any(|w| w == b"C22012"));

        // Force flush to LSM column blocks before shutdown and reopen.
        let (msgs, status) = c.simple_query("CHECKPOINT");
        assert_eq!(status, b'I');
        assert!(!msgs.iter().any(|m| m.tag == b'E'), "{msgs:?}");
        handle.shutdown().expect("shutdown");
    }

    // Reopen from disk (WAL + LSM column blocks) and verify exact types, aggregates, and values.
    let db = Database::open_with(dir.path(), DatabaseConfig::embedded()).expect("reopen");
    let rs_types = db
        .query(
            "SELECT pg_typeof(i2) AS t2, pg_typeof(i4) AS t4, pg_typeof(i8) AS t8, pg_typeof(r4) AS tr4 \
             FROM narrow_nums WHERE id = 2",
        )
        .expect("types query after reopen");
    let rt = rs_types.row(0);
    assert_eq!(rt.get("t2").unwrap(), &rizzdb_core::Value::text("smallint"));
    assert_eq!(rt.get("t4").unwrap(), &rizzdb_core::Value::text("integer"));
    assert_eq!(rt.get("t8").unwrap(), &rizzdb_core::Value::text("bigint"));
    assert_eq!(rt.get("tr4").unwrap(), &rizzdb_core::Value::text("real"));

    let rs = db
        .query(
            "SELECT SUM(i2) AS si2, pg_typeof(SUM(i2)) AS tsi2, SUM(r4) AS sr4, pg_typeof(SUM(r4)) AS tsr4, \
                    AVG(r4) AS ar4, pg_typeof(AVG(r4)) AS tar4 \
             FROM narrow_nums WHERE id IN (2, 3)",
        )
        .expect("agg query after reopen");
    let row = rs.row(0);
    assert_eq!(row.get("si2").unwrap(), &rizzdb_core::Value::Int64(32_777));
    assert_eq!(
        row.get("tsi2").unwrap(),
        &rizzdb_core::Value::text("bigint")
    );
    assert_eq!(row.get("sr4").unwrap(), &rizzdb_core::Value::float32(124.0));
    assert_eq!(row.get("tsr4").unwrap(), &rizzdb_core::Value::text("real"));
    assert_eq!(row.get("ar4").unwrap(), &rizzdb_core::Value::float(62.0));
    assert_eq!(
        row.get("tar4").unwrap(),
        &rizzdb_core::Value::text("double precision")
    );
    db.close().expect("close");
}

#[test]
fn pgwire_param_inference_union_coalesce_datetime_and_regclass() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = Database::create_with(dir.path(), DatabaseConfig::embedded()).expect("create");
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            ..Default::default()
        },
    )
    .expect("server");
    let mut c = ExtClient::connect_plain(handle.local_addr(), "app", None).expect("connect");

    let (_, status) =
        c.simple_query("CREATE TABLE p_inf (id INT PRIMARY KEY, b BIGINT, ts TIMESTAMP)");
    assert_eq!(status, b'I');
    let (_, status) =
        c.simple_query("INSERT INTO p_inf VALUES (10, 100, TIMESTAMP '2025-06-15 12:34:56')");
    assert_eq!(status, b'I');

    // Helper: Parse + Describe (unspecified param OIDs unless given) and assert param + column OIDs.
    let mut check_desc =
        |name: &str, sql: &str, hints: &[i32], exp_params: &[i32], exp_cols: &[i32]| {
            c.send_parse(name, sql, hints);
            c.send_describe(b'S', name);
            c.send_sync();
            let (msgs, status) = c.read_until_ready();
            assert_eq!(status, b'I', "status for {sql}: {msgs:?}");
            assert!(
                !msgs.iter().any(|m| m.tag == b'E'),
                "unexpected error for {sql}: {msgs:?}"
            );
            let pdesc = msgs
                .iter()
                .find(|m| m.tag == b't')
                .map(|m| parse_param_desc(&m.body))
                .expect("ParameterDescription");
            assert_eq!(pdesc, exp_params, "param OIDs for {sql}");
            let rdesc: Vec<i32> = msgs
                .iter()
                .find(|m| m.tag == b'T')
                .map(|m| {
                    parse_row_desc(&m.body)
                        .into_iter()
                        .map(|(_, oid, _)| oid)
                        .collect()
                })
                .expect("RowDescription");
            assert_eq!(rdesc, exp_cols, "col OIDs for {sql}");
        };

    check_desc(
        "p_coal",
        "SELECT COALESCE(id, $1) FROM p_inf",
        &[],
        &[23],
        &[23],
    );
    check_desc(
        "p_great",
        "SELECT GREATEST(b, $1) FROM p_inf",
        &[],
        &[20],
        &[20],
    );
    check_desc(
        "p_least",
        "SELECT LEAST(id, $1) FROM p_inf",
        &[],
        &[23],
        &[23],
    );
    check_desc(
        "p_nullif",
        "SELECT NULLIF(id, $1) FROM p_inf",
        &[],
        &[23],
        &[23],
    );
    check_desc(
        "p_coal_lit",
        "SELECT COALESCE('1', $1, id) FROM p_inf",
        &[],
        &[23],
        &[23],
    );
    check_desc(
        "p_union_r",
        "SELECT 1 UNION ALL SELECT $1",
        &[],
        &[23],
        &[23],
    );
    check_desc(
        "p_union_l",
        "SELECT $1 UNION ALL SELECT b FROM p_inf",
        &[],
        &[20],
        &[20],
    );
    check_desc(
        "p_union_3",
        "SELECT $1 UNION ALL SELECT $2 UNION ALL SELECT b FROM p_inf",
        &[],
        &[20, 20],
        &[20],
    );
    check_desc(
        "p_reuse",
        "SELECT $1 FROM p_inf WHERE id = $1",
        &[],
        &[23],
        &[23],
    );
    check_desc(
        "p_dtrunc",
        "SELECT DATE_TRUNC('day', $1)",
        &[],
        &[1114],
        &[1114],
    );
    check_desc(
        "p_extr",
        "SELECT EXTRACT(YEAR FROM $1)",
        &[],
        &[1114],
        &[701],
    );
    check_desc(
        "p_dpart",
        "SELECT DATE_PART($1, $2)",
        &[],
        &[25, 1114],
        &[701],
    );
    // ::regclass with unspecified $1 infers text -> Int64 (OID 20) consistently across Describe and Execute.
    check_desc("p_reg_txt", "SELECT $1::regclass", &[], &[25], &[20]);
    // ::regclass with explicit int8 $1 formats OID -> relation name Text (OID 25) consistently.
    check_desc("p_reg_oid", "SELECT $1::regclass", &[20], &[20], &[25]);

    // Execute p_union_r with binary int4 param and binary result format to prove wire agreement.
    c.send_bind("", "p_union_r", &[1], &[Some(&42_i32.to_be_bytes())], &[1]);
    c.send_execute("", 0);
    c.send_sync();
    let (msgs, status) = c.read_until_ready();
    assert_eq!(status, b'I');
    let union_vals: Vec<i32> = msgs
        .iter()
        .filter(|m| m.tag == b'D')
        .map(|m| {
            let row = parse_data_row(&m.body);
            i32::from_be_bytes(row[0].as_deref().unwrap().try_into().unwrap())
        })
        .collect();
    assert_eq!(union_vals, vec![1, 42]);

    // Execute p_reg_txt with binary result format: must return an 8-byte int8 OID matching pg_class.
    c.send_bind("", "p_reg_txt", &[0], &[Some(b"p_inf")], &[1]);
    c.send_execute("", 0);
    c.send_sync();
    let (msgs, status) = c.read_until_ready();
    assert_eq!(status, b'I');
    assert!(!msgs.iter().any(|m| m.tag == b'E'), "{msgs:?}");
    let oid_bytes = msgs
        .iter()
        .find(|m| m.tag == b'D')
        .map(|m| parse_data_row(&m.body)[0].clone().expect("non-null oid"))
        .expect("regclass row");
    let oid = i64::from_be_bytes(oid_bytes.as_slice().try_into().expect("8-byte int8 OID"));
    assert!(oid > 0);

    // Execute p_reg_oid with that OID: must return Text `"p_inf"`.
    c.send_bind("", "p_reg_oid", &[1], &[Some(&oid.to_be_bytes())], &[0]);
    c.send_execute("", 0);
    c.send_sync();
    let (msgs, status) = c.read_until_ready();
    assert_eq!(status, b'I');
    let name_bytes = msgs
        .iter()
        .find(|m| m.tag == b'D')
        .map(|m| parse_data_row(&m.body)[0].clone().expect("non-null name"))
        .expect("regclass name row");
    assert_eq!(name_bytes, b"p_inf");

    // Execute p_dtrunc with a timestamp text param.
    c.send_bind("", "p_dtrunc", &[0], &[Some(b"2025-06-15 12:34:56")], &[0]);
    c.send_execute("", 0);
    c.send_sync();
    let (msgs, status) = c.read_until_ready();
    assert_eq!(status, b'I');
    let trunc_row = msgs
        .iter()
        .find(|m| m.tag == b'D')
        .map(|m| parse_data_row(&m.body)[0].clone().expect("ts"))
        .expect("date_trunc row");
    assert_eq!(trunc_row, b"2025-06-15 00:00:00");

    c.terminate();
    handle.shutdown().expect("shutdown");
}

#[test]
fn pgwire_utc_only_timezone_startup_and_set() {
    use std::io::{Read as _, Write as _};
    use std::net::TcpStream;

    let db = Database::in_memory().expect("db");
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            ..Default::default()
        },
    )
    .expect("server");
    let addr = handle.local_addr();

    let send_startup = |pairs: &[(&str, &str)]| -> (Option<String>, bool) {
        let mut s = TcpStream::connect(addr).expect("connect");
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut payload = Vec::new();
        payload.extend_from_slice(&196_608u32.to_be_bytes());
        payload.extend_from_slice(b"user\0postgres\0database\0rizzdb\0");
        for (k, v) in pairs {
            payload.extend_from_slice(k.as_bytes());
            payload.push(0);
            payload.extend_from_slice(v.as_bytes());
            payload.push(0);
        }
        payload.push(0);
        let len = (payload.len() as u32 + 4).to_be_bytes();
        s.write_all(&len).unwrap();
        s.write_all(&payload).unwrap();
        s.flush().unwrap();
        let mut err_code = None;
        loop {
            let mut hdr = [0u8; 5];
            if s.read_exact(&mut hdr).is_err() {
                return (err_code, false);
            }
            let mlen = u32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize - 4;
            let mut body = vec![0u8; mlen];
            s.read_exact(&mut body).unwrap();
            match hdr[0] {
                b'E' => {
                    err_code = Some(parse_error_code_and_msg(&body));
                    return (err_code, false);
                }
                b'Z' => {
                    let _ = s.write_all(&[b'X', 0, 0, 0, 4]);
                    return (None, true);
                }
                _ => {}
            }
        }
    };

    // Valid startup TimeZone and options=-c timezone=... succeed for IANA, UTC, and fixed offsets.
    for (label, pairs) in [
        ("startup UTC", &[("TimeZone", "UTC")][..]),
        (
            "startup options -c timezone=Etc/UTC",
            &[("options", "-c timezone=Etc/UTC")][..],
        ),
        (
            "startup TimeZone=America/New_York",
            &[("TimeZone", "America/New_York")][..],
        ),
        (
            "startup options -c timezone=Europe/Prague",
            &[("options", "-c timezone=Europe/Prague")][..],
        ),
        (
            "startup options --timezone=+02:00",
            &[("options", "--timezone=+02:00")][..],
        ),
    ] {
        let (err, ok) = send_startup(pairs);
        assert!(ok && err.is_none(), "{label} failed: {err:?}");
    }

    // Invalid startup TimeZone fails with FATAL 22023.
    for (label, pairs) in [
        (
            "invalid startup TimeZone",
            &[("TimeZone", "Mars/Invalid")][..],
        ),
        (
            "invalid startup options -c timezone",
            &[("options", "-c timezone=NoSuch/Zone")][..],
        ),
    ] {
        let (err, ok) = send_startup(pairs);
        assert!(!ok, "{label} should fail startup");
        assert!(
            err.as_deref().is_some_and(|e| e.contains("22023")),
            "{label} expected 22023, got {err:?}"
        );
    }

    // Session SET timezone / SET TIME ZONE: accept UTC, IANA, POSIX, numeric, and INTERVAL offsets.
    let mut c = ExtClient::connect_plain(addr, "postgres", None).expect("connect");
    for ok_sql in [
        "SET timezone = 'UTC'",
        "SET timezone = 'Etc/UTC'",
        "SET timezone = 'GMT'",
        "SET timezone = '+00:00'",
        "SET TIME ZONE LOCAL",
        "SET TIME ZONE DEFAULT",
        "SET timezone = 'Europe/Prague'",
        "SET TIME ZONE 'America/New_York'",
        "SET timezone = '+02:00'",
        "SET TIME ZONE INTERVAL '+02:00'",
    ] {
        let mut q = ok_sql.as_bytes().to_vec();
        q.push(0);
        c.send_msg(b'Q', &q);
        c.flush();
        let (msgs, status) = c.read_until_ready();
        assert_eq!(status, b'I');
        assert!(!msgs.iter().any(|m| m.tag == b'E'), "{ok_sql}: {msgs:?}");
    }

    // Unrecognized timezone strings fail with 22023 and leave the session timezone unchanged.
    for bad_sql in [
        "SET timezone = 'Mars/Olympus_Mons'",
        "SET TIME ZONE 'Not/A_Real_Zone'",
        "SET TIME ZONE INTERVAL '200 hours'",
    ] {
        let mut q = bad_sql.as_bytes().to_vec();
        q.push(0);
        c.send_msg(b'Q', &q);
        c.flush();
        let (msgs, status) = c.read_until_ready();
        assert_eq!(status, b'I');
        let err = msgs
            .iter()
            .find(|m| m.tag == b'E')
            .map(|m| parse_error_code_and_msg(&m.body))
            .unwrap_or_else(|| panic!("expected 22023 for `{bad_sql}`"));
        assert!(
            err.contains("22023"),
            "expected 22023 for `{bad_sql}`, got {err}"
        );
    }

    // SET TIME ZONE 'Europe/Prague' updates SHOW timezone, current_setting('timezone'), and ParameterStatus.
    let mut set_p = b"SET TIME ZONE 'Europe/Prague'\0".to_vec();
    c.send_msg(b'Q', &set_p);
    c.flush();
    let (msgs, status) = c.read_until_ready();
    assert_eq!(status, b'I');
    assert!(!msgs.iter().any(|m| m.tag == b'E'), "{msgs:?}");
    assert!(
        msgs.iter()
            .any(|m| m.tag == b'S' && m.body == b"TimeZone\0Europe/Prague\0"),
        "expected ParameterStatus TimeZone=Europe/Prague, got {msgs:?}"
    );
    set_p.clear();

    for qsql in ["SHOW timezone", "SELECT current_setting('timezone')"] {
        let mut q = qsql.as_bytes().to_vec();
        q.push(0);
        c.send_msg(b'Q', &q);
        c.flush();
        let (msgs, _) = c.read_until_ready();
        let val = msgs
            .iter()
            .find(|m| m.tag == b'D')
            .map(|m| String::from_utf8(parse_data_row(&m.body)[0].clone().unwrap()).unwrap())
            .expect(qsql);
        assert_eq!(val, "Europe/Prague", "{qsql}");
    }

    // COPY FROM/TO under Europe/Prague interprets zone-less TIMESTAMPTZ in Prague time and formats
    // output in the active session timezone.
    {
        let mut q =
            b"CREATE TABLE tz_wire (id INT PRIMARY KEY, ts TIMESTAMPTZ NOT NULL)\0".to_vec();
        c.send_msg(b'Q', &q);
        c.flush();
        let (msgs, _) = c.read_until_ready();
        assert!(!msgs.iter().any(|m| m.tag == b'E'), "{msgs:?}");

        q = b"COPY tz_wire FROM STDIN\0".to_vec();
        c.send_msg(b'Q', &q);
        c.flush();
        let msg = c.read_msg().expect("CopyInResponse");
        assert_eq!(msg.tag, b'G', "expected CopyInResponse, got {msg:?}");
        c.send_msg(b'd', b"1\t2026-07-15 14:00:00\n");
        c.send_msg(b'c', &[]);
        c.flush();
        let (msgs, _) = c.read_until_ready();
        assert!(!msgs.iter().any(|m| m.tag == b'E'), "COPY FROM: {msgs:?}");

        q = b"COPY tz_wire TO STDOUT\0".to_vec();
        c.send_msg(b'Q', &q);
        c.flush();
        let (msgs, _) = c.read_until_ready();
        assert!(!msgs.iter().any(|m| m.tag == b'E'), "COPY TO: {msgs:?}");
        let copy_prague: String = msgs
            .iter()
            .filter(|m| m.tag == b'd')
            .map(|m| String::from_utf8(m.body.clone()).unwrap())
            .collect();
        assert_eq!(copy_prague, "1\t2026-07-15 14:00:00+02\n");

        // Parse once with an untyped TIMESTAMPTZ literal and execute under Prague vs UTC.
        let mut parse = Vec::new();
        parse
            .extend_from_slice(b"ps_tz\0SELECT id FROM tz_wire WHERE ts = '2026-07-15 14:00:00'\0");
        parse.extend_from_slice(&0_i16.to_be_bytes());
        c.send_msg(b'P', &parse);
        c.send_msg(b'S', &[]);
        c.flush();
        let (msgs, _) = c.read_until_ready();
        assert!(!msgs.iter().any(|m| m.tag == b'E'), "Parse ps_tz: {msgs:?}");

        let exec_ps = |cli: &mut ExtClient| -> Vec<String> {
            let mut bind = Vec::new();
            bind.extend_from_slice(b"\0ps_tz\0");
            bind.extend_from_slice(&0_i16.to_be_bytes());
            bind.extend_from_slice(&0_i16.to_be_bytes());
            bind.extend_from_slice(&0_i16.to_be_bytes());
            cli.send_msg(b'B', &bind);
            let mut ex = Vec::new();
            ex.extend_from_slice(b"\0");
            ex.extend_from_slice(&0_i32.to_be_bytes());
            cli.send_msg(b'E', &ex);
            cli.send_msg(b'S', &[]);
            cli.flush();
            let (msgs, _) = cli.read_until_ready();
            assert!(!msgs.iter().any(|m| m.tag == b'E'), "Exec ps_tz: {msgs:?}");
            msgs.iter()
                .filter(|m| m.tag == b'D')
                .map(|m| String::from_utf8(parse_data_row(&m.body)[0].clone().unwrap()).unwrap())
                .collect()
        };

        assert_eq!(exec_ps(&mut c), vec!["1".to_owned()]);

        q = b"SET TIME ZONE 'UTC'\0".to_vec();
        c.send_msg(b'Q', &q);
        c.flush();
        let (msgs, _) = c.read_until_ready();
        assert!(!msgs.iter().any(|m| m.tag == b'E'), "{msgs:?}");

        assert!(
            exec_ps(&mut c).is_empty(),
            "prepared statement must honor new UTC session TimeZone"
        );

        q = b"COPY tz_wire TO STDOUT\0".to_vec();
        c.send_msg(b'Q', &q);
        c.flush();
        let (msgs, _) = c.read_until_ready();
        let copy_utc: String = msgs
            .iter()
            .filter(|m| m.tag == b'd')
            .map(|m| String::from_utf8(m.body.clone()).unwrap())
            .collect();
        assert_eq!(copy_utc, "1\t2026-07-15 12:00:00+00\n");
    }

    c.terminate();
    handle.shutdown().expect("shutdown");
}

#[test]
fn pgwire_cross_width_param_pk_point_lookup_and_copy_validation() {
    let db = Database::in_memory().expect("db");
    db.execute("CREATE TABLE pt (id INT PRIMARY KEY, v BIGINT NOT NULL)")
        .unwrap();
    db.execute("CREATE TABLE ptb (id BIGINT PRIMARY KEY, v BIGINT NOT NULL)")
        .unwrap();
    db.execute("CREATE TABLE ucopy (id INT PRIMARY KEY, u UUID, xs INT[])")
        .unwrap();
    db.bulk_load(
        "pt",
        (0..500_i32).map(|i| {
            vec![
                rizzdb_core::Value::Int32(i),
                rizzdb_core::Value::Int64(i64::from(i) * 10),
            ]
        }),
    )
    .unwrap();
    db.bulk_load(
        "ptb",
        (0..500_i64).map(|i| {
            vec![
                rizzdb_core::Value::Int64(i),
                rizzdb_core::Value::Int64(i * 10),
            ]
        }),
    )
    .unwrap();

    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            ..Default::default()
        },
    )
    .expect("server");
    let mut c = ExtClient::connect_plain(handle.local_addr(), "postgres", None).expect("connect");

    let run_explain_ext =
        |c: &mut ExtClient, name: &str, sql: &str, oids: &[i32], params: &[&[u8]]| -> String {
            c.send_parse(name, sql, oids);
            let pfmts = vec![0i16; params.len()];
            let pvals: Vec<Option<&[u8]>> = params.iter().map(|b| Some(*b)).collect();
            c.send_bind("", name, &pfmts, &pvals, &[0]);
            c.send_execute("", 0);
            c.send_sync();
            let (msgs, status) = c.read_until_ready();
            assert_eq!(status, b'I');
            assert!(!msgs.iter().any(|m| m.tag == b'E'), "{sql}: {msgs:?}");
            msgs.iter()
                .filter(|m| m.tag == b'D')
                .map(|m| String::from_utf8(parse_data_row(&m.body)[0].clone().unwrap()).unwrap())
                .collect::<Vec<_>>()
                .join("\n")
        };

    // psycopg 3 default int2 OID (21) against INT4 and INT8 PKs, int8 OID (20) against INT4 PK,
    // explicit $1::int cast, and IN ($1, $2) with int2 OIDs must all plan RowPointLookup.
    for (name, sql, oids, params, expected_substr) in [
        (
            "p_i4_i2",
            "EXPLAIN SELECT v FROM pt WHERE id = $1",
            &[21i32][..],
            &[b"77".as_slice()][..],
            "RowPointLookup",
        ),
        (
            "p_i4_i8",
            "EXPLAIN SELECT v FROM pt WHERE id = $1",
            &[20i32][..],
            &[b"77".as_slice()][..],
            "RowPointLookup",
        ),
        (
            "p_i4_cast",
            "EXPLAIN SELECT v FROM pt WHERE id = $1::int",
            &[21i32][..],
            &[b"77".as_slice()][..],
            "RowPointLookup",
        ),
        (
            "p_i8_i2",
            "EXPLAIN SELECT v FROM ptb WHERE id = $1",
            &[21i32][..],
            &[b"77".as_slice()][..],
            "RowPointLookup",
        ),
        (
            "p_i4_in_i2",
            "EXPLAIN SELECT v FROM pt WHERE id IN ($1, $2)",
            &[21i32, 21][..],
            &[b"5".as_slice(), b"6".as_slice()][..],
            "RowPointLookup",
        ),
        (
            "p_i4_oor",
            "EXPLAIN SELECT v FROM pt WHERE id = $1",
            &[20i32][..],
            &[b"3000000000".as_slice()][..],
            "keys=[]",
        ),
    ] {
        let plan = run_explain_ext(&mut c, name, sql, oids, params);
        assert!(
            plan.contains(expected_substr) && !plan.contains("TableColumnsScan"),
            "{name} ({sql}) expected `{expected_substr}`, got:\n{plan}"
        );
    }

    // COPY FROM STDIN must reject invalid UUID and invalid INT[] payloads with 22P02 while
    // accepting canonical UUID and valid array payloads.
    for (label, payload, expect_ok) in [
        (
            "valid_copy",
            "1\tA0EEBC99-9C0B-4EF8-BB6D-6BB9BD380A11\t{1,2,3}\n",
            true,
        ),
        ("bad_uuid_copy", "2\tnot-a-uuid\t{1,2}\n", false),
        ("bad_array_copy", "3\t\\N\tnot-an-array\n", false),
        ("bad_array_elem_copy", "4\t\\N\t{1,abc}\n", false),
    ] {
        let mut q = b"COPY ucopy FROM STDIN".to_vec();
        q.push(0);
        c.send_msg(b'Q', &q);
        c.flush();
        let m = c.read_msg().expect("CopyInResponse");
        assert_eq!(m.tag, b'G', "{label}: expected CopyInResponse");
        c.send_msg(b'd', payload.as_bytes());
        c.send_msg(b'c', &[]);
        c.flush();
        let (msgs, status) = c.read_until_ready();
        assert_eq!(status, b'I');
        let err = msgs
            .iter()
            .find(|m| m.tag == b'E')
            .map(|m| parse_error_code_and_msg(&m.body));
        if expect_ok {
            assert!(err.is_none(), "{label} unexpectedly failed: {err:?}");
        } else {
            assert!(
                err.as_deref().is_some_and(|e| e.contains("22P02")),
                "{label} expected 22P02, got {err:?}"
            );
        }
    }

    c.terminate();
    handle.shutdown().expect("shutdown");
}

#[test]
fn pgwire_catalog_dependency_and_binder_sqlstates() {
    let db = Database::in_memory().expect("db");
    let cfg = ServerConfig {
        listen_addr: "127.0.0.1:0".to_owned(),
        ..ServerConfig::default()
    };
    let handle = Server::start(db, cfg).expect("start");
    let mut c = ExtClient::connect_plain(handle.local_addr(), "postgres", None).expect("connect");

    let run_expect_sqlstate = |client: &mut ExtClient, sql: &str, expected: &str| {
        let mut q = sql.as_bytes().to_vec();
        q.push(0);
        client.send_msg(b'Q', &q);
        client.flush();
        let (msgs, status) = client.read_until_ready();
        assert_eq!(status, b'I', "expected idle after `{sql}`");
        let err = msgs
            .iter()
            .find(|m| m.tag == b'E')
            .map(|m| parse_error_code_and_msg(&m.body));
        assert!(
            err.as_deref().is_some_and(|e| e.starts_with(expected)),
            "`{sql}` expected SQLSTATE {expected}, got {err:?}"
        );
    };

    for setup in [
        "CREATE TABLE dep_t (id SERIAL PRIMARY KEY, v INT)",
        "CREATE VIEW dep_v AS SELECT id, v FROM dep_t",
        "CREATE SCHEMA dep_s",
        "CREATE TABLE dep_s.x (k INT PRIMARY KEY)",
    ] {
        let mut q = setup.as_bytes().to_vec();
        q.push(0);
        c.send_msg(b'Q', &q);
        c.flush();
        let (msgs, status) = c.read_until_ready();
        assert_eq!(status, b'I');
        assert!(
            msgs.iter().all(|m| m.tag != b'E'),
            "setup `{setup}` failed: {msgs:?}"
        );
    }

    run_expect_sqlstate(&mut c, "DROP TABLE dep_t", "2BP01");
    run_expect_sqlstate(&mut c, "ALTER TABLE dep_t DROP COLUMN v", "2BP01");
    run_expect_sqlstate(
        &mut c,
        "ALTER TABLE dep_t ALTER COLUMN v TYPE TEXT",
        "0A000",
    );
    run_expect_sqlstate(&mut c, "DROP SEQUENCE dep_t_id_seq", "2BP01");
    run_expect_sqlstate(&mut c, "DROP SCHEMA dep_s", "2BP01");
    {
        let mut q = b"ALTER TABLE dep_t ADD COLUMN s SERIAL\0".to_vec();
        c.send_msg(b'Q', &q);
        c.flush();
        let (msgs, status) = c.read_until_ready();
        assert_eq!(status, b'I');
        assert!(
            msgs.iter().all(|m| m.tag != b'E'),
            "ADD COLUMN s SERIAL should succeed: {msgs:?}"
        );
        q.clear();
    }
    run_expect_sqlstate(&mut c, "VALUES (1), (2, 3)", "42601");

    c.terminate();
    handle.shutdown().expect("shutdown");
}

#[test]
fn pgwire_strict_utf8_nul_unknown_tag_stray_copy_and_search_path_cache() {
    let db = Database::in_memory().expect("db");
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            ..Default::default()
        },
    )
    .expect("server");
    let addr = handle.local_addr();

    // 1. Invalid UTF-8 in startup packet returns FATAL 22021.
    {
        let mut raw = TcpStream::connect(addr).expect("connect");
        raw.set_read_timeout(Some(Duration::from_secs(3)))
            .expect("timeout");
        let mut body = Vec::new();
        body.extend_from_slice(&196_608_i32.to_be_bytes());
        body.extend_from_slice(b"user\0bad\xff\xfe\0\0");
        let len = (body.len() + 4) as i32;
        raw.write_all(&len.to_be_bytes()).expect("w");
        raw.write_all(&body).expect("w");
        raw.flush().expect("flush");
        let mut buf = [0u8; 512];
        let n = raw.read(&mut buf).expect("read");
        assert!(n > 5 && buf[0] == b'E', "expected FATAL ErrorResponse");
        let err = parse_error_code_and_msg(&buf[5..n]);
        assert!(err.contains("22021"), "expected 22021, got {err}");
    }

    // 2. Non-UTF8 client_encoding in startup packet returns FATAL 0A000.
    {
        let mut raw = TcpStream::connect(addr).expect("connect");
        raw.set_read_timeout(Some(Duration::from_secs(3)))
            .expect("timeout");
        let mut body = Vec::new();
        body.extend_from_slice(&196_608_i32.to_be_bytes());
        body.extend_from_slice(b"user\0postgres\0client_encoding\0LATIN1\0\0");
        let len = (body.len() + 4) as i32;
        raw.write_all(&len.to_be_bytes()).expect("w");
        raw.write_all(&body).expect("w");
        raw.flush().expect("flush");
        let mut buf = [0u8; 512];
        let n = raw.read(&mut buf).expect("read");
        assert!(n > 5 && buf[0] == b'E', "expected FATAL ErrorResponse");
        let err = parse_error_code_and_msg(&buf[5..n]);
        assert!(err.contains("0A000"), "expected 0A000, got {err}");
    }

    let mut c = ExtClient::connect_plain(addr, "postgres", None).expect("connect");
    let run_q = |client: &mut ExtClient, sql: &str| {
        let mut q = sql.as_bytes().to_vec();
        q.push(0);
        client.send_msg(b'Q', &q);
        client.flush();
        client.read_until_ready()
    };

    let (msgs, status) = run_q(&mut c, "CREATE TABLE u8 (id INT PRIMARY KEY, s TEXT)");
    assert_eq!(status, b'I');
    assert!(msgs.iter().all(|m| m.tag != b'E'));

    // 3. Invalid UTF-8 and embedded NUL in Simple Query -> 22021.
    for raw_q in [
        b"INSERT INTO u8 VALUES (1, 'bad\xff\xfeutf')\0".as_slice(),
        b"INSERT INTO u8 VALUES (1, 'a\0b')\0".as_slice(),
    ] {
        c.send_msg(b'Q', raw_q);
        c.flush();
        let (msgs, status) = c.read_until_ready();
        assert_eq!(status, b'I');
        let err = msgs
            .iter()
            .find(|m| m.tag == b'E')
            .map(|m| parse_error_code_and_msg(&m.body))
            .expect("expected 22021 error");
        assert!(err.starts_with("22021"), "expected 22021, got {err}");
    }

    // 4. Embedded NUL and invalid UTF-8 in bound text parameters -> 22021.
    for bad_param in [b"a\0b".as_slice(), b"\xff\xfe".as_slice()] {
        c.send_parse("", "INSERT INTO u8 VALUES (2, $1)", &[25]);
        c.send_bind("", "", &[0], &[Some(bad_param)], &[0]);
        c.send_execute("", 0);
        c.send_sync();
        let (msgs, status) = c.read_until_ready();
        assert_eq!(status, b'I');
        let err = msgs
            .iter()
            .find(|m| m.tag == b'E')
            .map(|m| parse_error_code_and_msg(&m.body))
            .expect("expected 22021 error");
        assert!(err.starts_with("22021"), "expected 22021, got {err}");
    }

    // 5. Shared SQL scanner: E'it\'s; ok', dollar quoting, BEGIN/*c*/, DEALLOCATE "my stmt",
    //    and unterminated block comment rejection.
    let (msgs, status) = run_q(
        &mut c,
        r"INSERT INTO u8 VALUES (3, E'it\'s; ok'); INSERT INTO u8 VALUES (4, $$a;b$$)",
    );
    assert_eq!(status, b'I');
    assert!(msgs.iter().all(|m| m.tag != b'E'), "{msgs:?}");
    let (msgs, status) = run_q(&mut c, "SELECT s FROM u8 ORDER BY id");
    assert_eq!(status, b'I');
    let vals: Vec<String> = msgs
        .iter()
        .filter(|m| m.tag == b'D')
        .map(|m| String::from_utf8(parse_data_row(&m.body)[0].clone().expect("non-null")).unwrap())
        .collect();
    assert_eq!(vals, vec!["it's; ok", "a;b"]);

    let (msgs, status) = run_q(&mut c, "BEGIN/*c*/");
    assert_eq!(status, b'T');
    assert!(msgs.iter().all(|m| m.tag != b'E'));
    let (msgs, status) = run_q(&mut c, "COMMIT/*done*/");
    assert_eq!(status, b'I');
    assert!(msgs.iter().all(|m| m.tag != b'E'));

    c.send_parse("my stmt", "SELECT 1", &[]);
    c.send_sync();
    let (msgs, status) = c.read_until_ready();
    assert_eq!(status, b'I');
    assert!(msgs.iter().all(|m| m.tag != b'E'));
    let (msgs, status) = run_q(&mut c, "DEALLOCATE \"my stmt\"");
    assert_eq!(status, b'I');
    assert!(msgs.iter().all(|m| m.tag != b'E'));

    let (msgs, status) = run_q(&mut c, "SELECT 1 /* unterminated");
    assert_eq!(status, b'I');
    assert!(msgs.iter().any(|m| m.tag == b'E'));

    // 6. Stray CopyData / CopyDone / CopyFail outside COPY are silently ignored.
    c.send_msg(b'd', b"1\tx\n");
    c.send_msg(b'c', &[]);
    c.send_msg(b'f', b"oops\0");
    let mut after_q = b"SELECT 77\0".to_vec();
    c.send_msg(b'Q', &after_q);
    c.flush();
    let (msgs, status) = c.read_until_ready();
    assert_eq!(status, b'I');
    assert!(msgs.iter().all(|m| m.tag != b'E'), "{msgs:?}");
    let row = msgs
        .iter()
        .find(|m| m.tag == b'D')
        .map(|m| parse_data_row(&m.body)[0].clone().expect("val"))
        .expect("row");
    assert_eq!(row, b"77");

    // 7. Unknown wire tags ('F' and 0x00) in an extended pipeline enter skip_until_sync, emit ONE
    //    ErrorResponse (with no interior NUL in message) and ONE ReadyForQuery at Sync.
    for bad_tag in [b'F', 0x00u8] {
        c.send_parse("", "INSERT INTO u8 VALUES (99, 'rolled_back')", &[]);
        c.send_bind("", "", &[], &[], &[]);
        c.send_execute("", 0);
        c.send_msg(bad_tag, &[0, 0, 0, 0]);
        c.send_parse("", "INSERT INTO u8 VALUES (100, 'skipped')", &[]);
        c.send_bind("", "", &[], &[], &[]);
        c.send_execute("", 0);
        c.send_sync();
        let (msgs, status) = c.read_until_ready();
        assert_eq!(status, b'I');
        let errs: Vec<&WireMsg> = msgs.iter().filter(|m| m.tag == b'E').collect();
        assert_eq!(errs.len(), 1, "expected exactly 1 ErrorResponse: {msgs:?}");
        let err = parse_error_code_and_msg(&errs[0].body);
        assert!(err.starts_with("0A000"), "expected 0A000, got {err}");
        // Verify clean cstring field structure (no stray NUL bytes inside M).
        assert!(
            err.contains("0x"),
            "expected hex tag in ErrorResponse message: {err}"
        );
    }
    after_q.clear();
    let (msgs, status) = run_q(&mut c, "SELECT COUNT(*) FROM u8 WHERE id >= 99");
    assert_eq!(status, b'I');
    let cnt = msgs
        .iter()
        .find(|m| m.tag == b'D')
        .map(|m| parse_data_row(&m.body)[0].clone().expect("cnt"))
        .expect("cnt row");
    assert_eq!(cnt, b"0");

    // 8. Prepared statement cached_desc invalidates when SET search_path changes target schema.
    for setup in [
        "CREATE SCHEMA sp1",
        "CREATE SCHEMA sp2",
        "CREATE TABLE sp1.items (v INT PRIMARY KEY)",
        "CREATE TABLE sp2.items (v TEXT PRIMARY KEY)",
        "SET search_path = sp1",
    ] {
        let (msgs, status) = run_q(&mut c, setup);
        assert_eq!(status, b'I');
        assert!(msgs.iter().all(|m| m.tag != b'E'), "{setup}: {msgs:?}");
    }
    c.send_parse("sp_stmt", "SELECT v FROM items", &[]);
    c.send_describe(b'S', "sp_stmt");
    c.send_sync();
    let (msgs, status) = c.read_until_ready();
    assert_eq!(status, b'I');
    assert!(msgs.iter().any(|m| m.tag == b'T'));

    let (msgs, status) = run_q(&mut c, "SET search_path = sp2");
    assert_eq!(status, b'I');
    assert!(msgs.iter().all(|m| m.tag != b'E'));

    // Re-describing after SET search_path = sp2 must not return stale sp1 INT4 metadata; because
    // result column type changed from INT4 to TEXT, it must fail with RESULT_SHAPE_CHANGED.
    c.send_describe(b'S', "sp_stmt");
    c.send_sync();
    let (msgs, status) = c.read_until_ready();
    assert_eq!(status, b'I');
    assert!(
        msgs.iter().any(|m| m.tag == b'E'),
        "expected cached_desc invalidation error on search_path shape change, got {msgs:?}"
    );

    c.terminate();
    handle.shutdown().expect("shutdown");
}

#[test]
#[allow(clippy::disallowed_methods)]
fn pgwire_backpressure_cancel_and_copy_out_never_corrupt_framing() {
    let db = Database::in_memory().expect("db");
    db.execute("CREATE TABLE bp_big (id INT PRIMARY KEY, pad TEXT NOT NULL)")
        .expect("create");
    let pad = "x".repeat(400);
    db.bulk_load(
        "bp_big",
        (0..2_000_i32).map(|i| vec![rizzdb::Value::Int32(i), rizzdb::Value::text(&pad)]),
    )
    .expect("seed");

    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            ..Default::default()
        },
    )
    .expect("server");
    let addr = handle.local_addr();

    for (label, sql) in [
        (
            "select_stream",
            "SELECT a.id, REPEAT(a.pad, 10) FROM bp_big a, bp_big b",
        ),
        (
            "copy_to_stdout",
            "COPY (SELECT a.id, REPEAT(a.pad, 10) FROM bp_big a, bp_big b) TO STDOUT",
        ),
    ] {
        let mut c = ExtClient::connect_plain(addr, "postgres", None).expect(label);
        let (pid, secret) = c.backend_key.expect("backend key");
        let mut q = sql.as_bytes().to_vec();
        q.push(0);
        c.send_msg(b'Q', &q);
        c.flush();

        // Pause reading so TCP send buffers fill, then send CancelRequest while server is blocked.
        let cancel_addr = addr;
        let cancel_thread = thread::spawn(move || {
            thread::sleep(Duration::from_millis(200));
            if let Ok(mut k) = TcpStream::connect(cancel_addr) {
                let mut pkt = Vec::with_capacity(16);
                pkt.extend_from_slice(&16_i32.to_be_bytes());
                pkt.extend_from_slice(&80_877_102_i32.to_be_bytes());
                pkt.extend_from_slice(&pid.to_be_bytes());
                pkt.extend_from_slice(&secret.to_be_bytes());
                let _ = k.write_all(&pkt);
                let _ = k.flush();
            }
        });
        thread::sleep(Duration::from_millis(500));
        c.stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("timeout");

        let mut raw = Vec::new();
        let mut tmp = [0u8; 65_536];
        let mut saw_eof = false;
        loop {
            match c.stream.read(&mut tmp) {
                Ok(0) => {
                    saw_eof = true;
                    break;
                }
                Ok(n) => {
                    raw.extend_from_slice(&tmp[..n]);
                    if raw.ends_with(b"Z\0\0\0\x05I") {
                        break;
                    }
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    break;
                }
                Err(_) => {
                    saw_eof = true;
                    break;
                }
            }
        }
        cancel_thread.join().expect("cancel join");

        // Walk every frame from offset 0: every complete frame MUST have a valid tag and length.
        // If a frame was truncated at EOF (server poisoned & closed mid-write), no `ReadyForQuery`
        // may follow and the socket must be closed.
        let mut pos = 0usize;
        let mut saw_z = false;
        let mut saw_e57014 = false;
        let mut truncated_at_eof = false;
        while pos + 5 <= raw.len() {
            let tag = raw[pos];
            let len = i32::from_be_bytes(raw[pos + 1..pos + 5].try_into().expect("len"));
            assert!(
                matches!(tag, b'T' | b'D' | b'H' | b'd' | b'c' | b'C' | b'E' | b'Z')
                    && (4..=(16 * 1024 * 1024)).contains(&len),
                "{label}: corrupt pgwire header at offset {pos}: tag=0x{tag:02x} len={len}"
            );
            let end = pos + 1 + (len as usize);
            if end > raw.len() {
                truncated_at_eof = true;
                break;
            }
            let body = &raw[pos + 5..end];
            if tag == b'E' && parse_error_code_and_msg(body).starts_with("57014") {
                saw_e57014 = true;
            } else if tag == b'Z' {
                saw_z = true;
            }
            pos = end;
        }
        if truncated_at_eof {
            assert!(
                saw_eof && !saw_z,
                "{label}: truncated frame must close cleanly without ReadyForQuery (saw_eof={saw_eof}, saw_z={saw_z})"
            );
        } else if saw_z {
            assert!(
                saw_e57014,
                "{label}: open ReadyForQuery after cancel must include 57014"
            );
            // Connection stayed cleanly synchronized: verify next query works.
            let mut probe = b"SELECT 4242\0".to_vec();
            c.send_msg(b'Q', &probe);
            c.flush();
            let (msgs, status) = c.read_until_ready();
            assert_eq!(status, b'I');
            assert!(msgs.iter().any(|m| m.tag == b'D'));
            probe.clear();
        } else {
            assert!(
                saw_eof,
                "{label}: expected either clean 57014+ReadyForQuery or clean EOF close"
            );
        }
    }

    handle.shutdown().expect("shutdown");
}

#[test]
#[allow(clippy::disallowed_methods)]
fn server_fail_closed_empty_password_and_fast_blocking_accept() {
    // 1. Server::start must reject an empty AuthConfig password rather than accepting empty auth.
    let db_empty = Database::in_memory().expect("db");
    let err = Server::start(
        db_empty,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            auth: Some(AuthConfig {
                user: Some("admin".to_owned()),
                password: String::new(),
                method: AuthMethod::ScramSha256,
            }),
            ..Default::default()
        },
    )
    .err()
    .expect("empty AuthConfig password must fail closed");
    assert!(
        err.to_string().contains("empty"),
        "expected empty password error, got {err}"
    );

    // 2. Blocking accept loop wakes immediately (no 10 ms sleep per connection).
    let db = Database::in_memory().expect("db");
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            ..Default::default()
        },
    )
    .expect("server");
    let addr = handle.local_addr();
    let mut samples_us = Vec::with_capacity(20);
    for _ in 0..20 {
        let t0 = std::time::Instant::now();
        let c = ExtClient::connect_plain(addr, "postgres", None).expect("connect");
        samples_us.push(t0.elapsed().as_micros());
        c.terminate();
    }
    samples_us.sort_unstable();
    let median_ms = samples_us[samples_us.len() / 2] as f64 / 1000.0;
    assert!(
        median_ms < 5.0,
        "expected blocking accept median connect latency < 5 ms (was ~10 ms with sleep), got {median_ms:.2} ms"
    );

    handle.shutdown().expect("shutdown");
}

#[test]
fn pgwire_hostile_binary_array_utf8_numeric_float_and_ddl_desync() {
    let db = Database::in_memory().expect("db");
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            ..Default::default()
        },
    )
    .expect("server");
    let mut c = ExtClient::connect_plain(handle.local_addr(), "app", None).expect("connect");

    // 1. Hostile binary array Bind payloads (20 B OOM header and 28 B zero-dim CPU-spin header).
    c.send_parse("arr_s", "SELECT $1::INT4[]", &[1007]);
    c.send_sync();
    c.read_until_ready();

    let mut oom_payload = Vec::new();
    oom_payload.extend_from_slice(&1_i32.to_be_bytes());
    oom_payload.extend_from_slice(&0_i32.to_be_bytes());
    oom_payload.extend_from_slice(&23_i32.to_be_bytes());
    oom_payload.extend_from_slice(&i32::MAX.to_be_bytes());
    oom_payload.extend_from_slice(&1_i32.to_be_bytes());
    assert_eq!(oom_payload.len(), 20);

    let mut spin_payload = Vec::new();
    spin_payload.extend_from_slice(&2_i32.to_be_bytes());
    spin_payload.extend_from_slice(&0_i32.to_be_bytes());
    spin_payload.extend_from_slice(&23_i32.to_be_bytes());
    spin_payload.extend_from_slice(&i32::MAX.to_be_bytes());
    spin_payload.extend_from_slice(&1_i32.to_be_bytes());
    spin_payload.extend_from_slice(&0_i32.to_be_bytes());
    spin_payload.extend_from_slice(&1_i32.to_be_bytes());
    assert_eq!(spin_payload.len(), 28);

    for payload in [&oom_payload, &spin_payload] {
        c.send_bind("", "arr_s", &[1], &[Some(payload.as_slice())], &[0]);
        c.send_execute("", 0);
        c.send_sync();
        let (msgs, _) = c.read_until_ready();
        let err = msgs.iter().find(|m| m.tag == b'E').expect("ErrorResponse");
        assert!(
            err.body.windows(6).any(|w| w == b"C22P02"),
            "expected 22P02 for hostile binary array, got {:?}",
            String::from_utf8_lossy(&err.body)
        );
    }

    // 2. Multi-byte UTF-8 hostile inputs (DEALLOCATE, UUID, TIMESTAMPTZ) never panic.
    let (dealloc_msgs, _) = c.simple_query("DEALLOCATE éééé");
    let dealloc_err = dealloc_msgs
        .iter()
        .find(|m| m.tag == b'E')
        .expect("ErrorResponse for nonexistent DEALLOCATE");
    assert!(
        dealloc_err.body.windows(6).any(|w| w == b"C26000"),
        "expected SQLSTATE 26000 for DEALLOCATE of nonexistent multi-byte UTF-8 name, got {:?}",
        String::from_utf8_lossy(&dealloc_err.body)
    );
    for sql in [
        "SELECT 'aaaaaaaaé'::uuid",
        "SELECT '2026-01-01 00:00:00+éé'::timestamptz",
        "SELECT '2026-01-01é'::timestamptz",
    ] {
        let (msgs, _) = c.simple_query(sql);
        assert!(
            msgs.iter().any(|m| m.tag == b'E'),
            "expected ErrorResponse for {sql:?}"
        );
    }
    // Connection remains healthy after hostile inputs.
    let (ok_msgs, _) = c.simple_query("SELECT 1");
    assert!(ok_msgs.iter().any(|m| m.tag == b'D'));

    // 3. Lossless binary NUMERIC[] DataRow round-trip (>6 fractional digits).
    c.send_parse("num_arr_s", "SELECT $1::NUMERIC[]", &[1231]);
    let raw_num_arr = "{0.12345678901234567890,-99999999999999999999.123456789012,NULL}";
    c.send_bind(
        "",
        "num_arr_s",
        &[0],
        &[Some(raw_num_arr.as_bytes())],
        &[1], // binary result format
    );
    c.send_execute("", 0);
    c.send_sync();
    let (msgs, _) = c.read_until_ready();
    assert!(
        !msgs.iter().any(|m| m.tag == b'E'),
        "unexpected binary NUMERIC[] error: {:?}",
        msgs.iter()
            .filter(|m| m.tag == b'E')
            .map(|m| String::from_utf8_lossy(&m.body).into_owned())
            .collect::<Vec<_>>()
    );
    let data_row = msgs.iter().find(|m| m.tag == b'D').expect("DataRow");
    let ncols = i16::from_be_bytes([data_row.body[0], data_row.body[1]]);
    assert_eq!(ncols, 1);
    let cell_len = i32::from_be_bytes([
        data_row.body[2],
        data_row.body[3],
        data_row.body[4],
        data_row.body[5],
    ]) as usize;
    let bin_cell = &data_row.body[6..6 + cell_len];
    let decoded = rizzdb_core::array::decode_pg_binary_array(
        bin_cell,
        Some(
            rizzdb_core::types::ArrayElemType::Decimal {
                precision: 38,
                scale: 6,
            }
            .to_data_type(),
        ),
    )
    .expect("valid binary NUMERIC[]");
    assert_eq!(decoded, raw_num_arr);

    // Round-trip the binary NUMERIC[] cell back as a binary parameter.
    c.send_bind("", "num_arr_s", &[1], &[Some(bin_cell)], &[0]);
    c.send_execute("", 0);
    c.send_sync();
    let (msgs, _) = c.read_until_ready();
    let data_row = msgs.iter().find(|m| m.tag == b'D').expect("DataRow");
    let cell_len = i32::from_be_bytes([
        data_row.body[2],
        data_row.body[3],
        data_row.body[4],
        data_row.body[5],
    ]) as usize;
    assert_eq!(&data_row.body[6..6 + cell_len], raw_num_arr.as_bytes());

    // 4. Strict text-format float overflow in Extended Bind (22003), while Infinity/NaN still pass.
    c.send_parse("f8_s", "SELECT $1::FLOAT8", &[701]);
    c.send_parse("f4_s", "SELECT $1::FLOAT4", &[700]);
    c.send_sync();
    c.read_until_ready();

    for (stmt, bad_lit) in [("f8_s", "1e400"), ("f8_s", "-1e400"), ("f4_s", "1e40")] {
        c.send_bind("", stmt, &[0], &[Some(bad_lit.as_bytes())], &[0]);
        c.send_execute("", 0);
        c.send_sync();
        let (msgs, _) = c.read_until_ready();
        let err = msgs.iter().find(|m| m.tag == b'E').expect("ErrorResponse");
        assert!(
            err.body.windows(6).any(|w| w == b"C22003"),
            "expected 22003 for {stmt}({bad_lit:?}), got {:?}",
            String::from_utf8_lossy(&err.body)
        );
    }
    for ok_lit in ["Infinity", "-Infinity", "NaN"] {
        c.send_bind("", "f8_s", &[0], &[Some(ok_lit.as_bytes())], &[0]);
        c.send_execute("", 0);
        c.send_sync();
        let (msgs, _) = c.read_until_ready();
        assert!(
            !msgs.iter().any(|m| m.tag == b'E') && msgs.iter().any(|m| m.tag == b'D'),
            "expected {ok_lit:?} to succeed"
        );
    }

    // 5a. Extended Query DDL desync: Parse -> Describe(S) -> Bind (no Describe(P)) -> DDL -> Execute.
    c.simple_query("CREATE TABLE ddl_desync (id INT PRIMARY KEY, v TEXT)");
    c.simple_query("INSERT INTO ddl_desync VALUES (1, 'ok')");
    c.simple_query("BEGIN");
    c.send_parse("ds_s", "SELECT * FROM ddl_desync", &[]);
    c.send_describe(b'S', "ds_s");
    c.send_bind("ds_p", "ds_s", &[], &[], &[1]);
    c.send_sync();
    let (msgs, _) = c.read_until_ready();
    assert!(
        msgs.iter().any(|m| m.tag == b'T'),
        "RowDescription from Describe(S)"
    );
    c.simple_query("ALTER TABLE ddl_desync ADD COLUMN extra INT");
    c.send_execute("ds_p", 0);
    c.send_sync();
    let (msgs, _) = c.read_until_ready();
    assert!(
        !msgs.iter().any(|m| m.tag == b'D'),
        "must not emit DataRow with mismatched shape"
    );
    let err = msgs.iter().find(|m| m.tag == b'E').expect("ErrorResponse");
    assert!(
        err.body.windows(6).any(|w| w == b"C0A000"),
        "expected 0A000 on post-DDL Execute without Describe(P), got {:?}",
        String::from_utf8_lossy(&err.body)
    );
    c.simple_query("ROLLBACK");

    // 5b. Extended Query DDL desync under staged DDL:
    //     BEGIN -> ALTER TABLE (staged) -> Parse -> Describe(S) -> ROLLBACK -> Bind fails with 0A000.
    c.simple_query("BEGIN");
    c.simple_query("ALTER TABLE ddl_desync ADD COLUMN staged_col INT");
    c.send_parse("staged_s", "SELECT * FROM ddl_desync", &[]);
    c.send_describe(b'S', "staged_s");
    c.send_sync();
    let (msgs, _) = c.read_until_ready();
    assert!(
        msgs.iter().any(|m| m.tag == b'T'),
        "RowDescription under staged DDL"
    );
    c.simple_query("ROLLBACK");

    c.send_bind("staged_p", "staged_s", &[], &[], &[0]);
    c.send_sync();
    let (msgs, _) = c.read_until_ready();
    let err = msgs.iter().find(|m| m.tag == b'E').expect("ErrorResponse");
    assert!(
        err.body.windows(6).any(|w| w == b"C0A000"),
        "expected 0A000 when binding after ROLLBACK of staged DDL, got {:?}",
        String::from_utf8_lossy(&err.body)
    );

    // 6. Nested binary array element OID (stack-overflow vector) and element OID mismatch
    //    must be rejected cleanly at Bind without crashing or returning corrupt array text.
    let mut nested_int4 = Vec::new();
    for level in (1..=64usize).rev() {
        nested_int4.extend_from_slice(&1i32.to_be_bytes());
        nested_int4.extend_from_slice(&0i32.to_be_bytes());
        nested_int4.extend_from_slice(&1007i32.to_be_bytes()); // nested INT4[] OID
        nested_int4.extend_from_slice(&1i32.to_be_bytes());
        nested_int4.extend_from_slice(&1i32.to_be_bytes());
        nested_int4.extend_from_slice(&(((level - 1) * 24) as i32).to_be_bytes());
    }
    c.send_parse("bad_arr_oid", "SELECT $1", &[1007]);
    c.send_bind("", "bad_arr_oid", &[1], &[Some(&nested_int4)], &[0]);
    c.send_execute("", 0);
    c.send_sync();
    let (msgs, _) = c.read_until_ready();
    assert!(
        msgs.iter().any(|m| m.tag == b'E') && !msgs.iter().any(|m| m.tag == b'D'),
        "nested binary array element OID must fail cleanly"
    );

    let mut text_in_int4 = Vec::new();
    text_in_int4.extend_from_slice(&1i32.to_be_bytes());
    text_in_int4.extend_from_slice(&0i32.to_be_bytes());
    text_in_int4.extend_from_slice(&25i32.to_be_bytes()); // TEXT OID inside INT4[]
    text_in_int4.extend_from_slice(&1i32.to_be_bytes());
    text_in_int4.extend_from_slice(&1i32.to_be_bytes());
    text_in_int4.extend_from_slice(&10i32.to_be_bytes());
    text_in_int4.extend_from_slice(b"not_an_int");
    c.send_bind("", "bad_arr_oid", &[1], &[Some(&text_in_int4)], &[0]);
    c.send_execute("", 0);
    c.send_sync();
    let (msgs, _) = c.read_until_ready();
    assert!(
        msgs.iter().any(|m| m.tag == b'E') && !msgs.iter().any(|m| m.tag == b'D'),
        "mismatched TEXT element OID inside binary INT4[] must fail cleanly"
    );

    // 7. Schema-first search_path shadowing for COPY TO STDOUT and COPY FROM STDIN:
    //    view `s_copy.cp_rel` shadows base table `public.cp_rel`.
    c.simple_query("CREATE SCHEMA s_copy");
    c.simple_query("CREATE TABLE public.cp_rel (a INT PRIMARY KEY)");
    c.simple_query("INSERT INTO public.cp_rel VALUES (1)");
    c.simple_query("CREATE VIEW s_copy.cp_rel AS SELECT 2 AS a");
    c.simple_query("SET search_path TO s_copy, public");

    let (msgs, status) = c.simple_query("COPY cp_rel TO STDOUT");
    assert_eq!(status, b'I');
    assert!(
        msgs.iter().any(|m| m.tag == b'E') && !msgs.iter().any(|m| m.tag == b'H'),
        "COPY TO STDOUT must fail when view s_copy.cp_rel shadows public.cp_rel"
    );

    let (msgs, status) = c.simple_query("COPY cp_rel FROM STDIN");
    assert_eq!(status, b'I');
    assert!(
        msgs.iter().any(|m| m.tag == b'E') && !msgs.iter().any(|m| m.tag == b'G'),
        "COPY FROM STDIN must fail when view s_copy.cp_rel shadows public.cp_rel"
    );

    let (msgs, status) = c.simple_query("SELECT a FROM public.cp_rel");
    assert_eq!(status, b'I');
    assert_eq!(
        msgs.iter().filter(|m| m.tag == b'D').count(),
        1,
        "public.cp_rel must remain untouched"
    );

    c.terminate();
    handle.shutdown().expect("shutdown");
}

#[test]
fn pgwire_array_column_materialization_enforces_query_memory_limit() {
    let db = Database::in_memory().expect("db");
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            query_memory_limit: Some(512 * 1024),
            ..Default::default()
        },
    )
    .expect("server");
    assert_eq!(
        handle.database_metrics().query_memory_limit_bytes,
        Some(512 * 1024)
    );
    let mut c = ExtClient::connect_plain(handle.local_addr(), "rizz", None).expect("connect");
    c.simple_query("CREATE TABLE arr_wire (id INT PRIMARY KEY, tags TEXT[])");
    let big = "a".repeat(40_000);
    for id in 0..30 {
        c.simple_query(&format!(
            "INSERT INTO arr_wire VALUES ({id}, ARRAY['{big}', '{big}'])"
        ));
    }
    let (msgs, status) = c.simple_query("SELECT id, tags FROM arr_wire");
    assert_eq!(status, b'I');
    let err = msgs
        .iter()
        .find(|m| m.tag == b'E')
        .expect("oversized Array query over pgwire must fail with 53200");
    let code_msg = parse_error_code_and_msg(&err.body);
    assert!(
        code_msg.starts_with("53200:"),
        "expected SQLSTATE 53200, got {code_msg}"
    );
    c.terminate();
    handle.shutdown().expect("shutdown");
}

#[test]
fn pgwire_spilled_lag_lead_large_offset_bounded_memory() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = Database::create_with(
        dir.path(),
        DatabaseConfig {
            workers: 0,
            query_memory_limit: Some(128 * 1024),
            ..Default::default()
        },
    )
    .expect("db");
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            ..Default::default()
        },
    )
    .expect("server");
    let mut c = ExtClient::connect_plain(handle.local_addr(), "rizz", None).expect("connect");
    c.simple_query("CREATE TABLE lag_wire (id INT PRIMARY KEY, body TEXT)");
    let pad = "x".repeat(512);
    let mut vals = Vec::with_capacity(400);
    for id in 0..400 {
        vals.push(format!("({id}, '{pad}-{id:04}')"));
    }
    for chunk in vals.chunks(100) {
        let (msgs, status) =
            c.simple_query(&format!("INSERT INTO lag_wire VALUES {}", chunk.join(", ")));
        assert_eq!(status, b'I');
        assert!(
            msgs.iter().all(|m| m.tag != b'E'),
            "insert failed: {msgs:?}"
        );
    }

    // Tight 128 KiB pool forces window partition spill; i64::MAX and large offsets must stream in
    // O(1) RAM without OOM/overflow and return exact defaults.
    let (msgs, status) = c.simple_query(
        "SELECT id, LAG(id, 9223372036854775807, -1) OVER (ORDER BY body, id) AS lg_max, \
         LAG(id, 3, -9) OVER (ORDER BY body, id) AS lg3, \
         LEAD(id, 9223372036854775807, -2) OVER (ORDER BY body, id) AS ld_max \
         FROM lag_wire ORDER BY id ASC LIMIT 5",
    );
    assert_eq!(status, b'I');
    assert!(
        msgs.iter().all(|m| m.tag != b'E'),
        "spilled LAG/LEAD over pgwire failed: {msgs:?}"
    );
    let data_rows: Vec<_> = msgs.iter().filter(|m| m.tag == b'D').collect();
    assert_eq!(data_rows.len(), 5);
    assert_eq!(
        handle.database_metrics().query_memory_used_bytes,
        0,
        "query memory must return to 0 after spilled LAG/LEAD"
    );

    c.terminate();
    handle.shutdown().expect("shutdown");
}

#[test]
fn readonly_principal_enforces_immutable_read_only_and_rejects_maintenance() {
    // 1. Validate Server::start rejects invalid readonly_auth configurations.
    for bad_cfg in [
        // readonly_auth without primary auth
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            auth: None,
            readonly_auth: Some(AuthConfig::scram_sha256(Some("ro".to_owned()), "ro-secret")),
            ..Default::default()
        },
        // primary auth without explicit username
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            auth: Some(AuthConfig::scram_sha256(None, "rw-secret")),
            readonly_auth: Some(AuthConfig::scram_sha256(Some("ro".to_owned()), "ro-secret")),
            ..Default::default()
        },
        // duplicate username
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            auth: Some(AuthConfig::scram_sha256(
                Some("same".to_owned()),
                "rw-secret",
            )),
            readonly_auth: Some(AuthConfig::scram_sha256(
                Some("same".to_owned()),
                "ro-secret",
            )),
            ..Default::default()
        },
        // mismatched auth method
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            auth: Some(AuthConfig::scram_sha256(Some("rw".to_owned()), "rw-secret")),
            readonly_auth: Some(AuthConfig::cleartext(Some("ro".to_owned()), "ro-secret")),
            ..Default::default()
        },
    ] {
        let db = Database::in_memory().expect("db");
        assert!(
            Server::start(db, bad_cfg).is_err(),
            "expected Server::start to reject invalid readonly_auth config"
        );
    }

    // 2. Start server with SCRAM RW + RO principals and allow_maintenance=true + backup_root.
    let backup_dir = tempfile::tempdir().expect("backup dir");
    let db = Database::in_memory().expect("db");
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            auth: Some(AuthConfig::scram_sha256(
                Some("admin".to_owned()),
                "rw-secret-pw",
            )),
            readonly_auth: Some(AuthConfig::scram_sha256(
                Some("reader".to_owned()),
                "ro-secret-pw",
            )),
            allow_maintenance: true,
            backup_root: Some(backup_dir.path().to_path_buf()),
            ..Default::default()
        },
    )
    .expect("server");
    let addr = handle.local_addr();

    // Cross-principal password swap fails with 28P01.
    let swap_err = ExtClient::connect_plain(addr, "admin", Some("ro-secret-pw"))
        .err()
        .expect("swapped password must fail");
    assert!(swap_err.starts_with("28P01:"), "got {swap_err}");

    // RW principal seeds table and sequence and runs maintenance cleanly.
    let mut rw = ExtClient::connect_plain(addr, "admin", Some("rw-secret-pw")).expect("rw login");
    for sql in [
        "CREATE TABLE items (id INT PRIMARY KEY, v TEXT)",
        "CREATE SEQUENCE s1 START 10",
        "INSERT INTO items VALUES (1, 'alpha'), (2, 'beta')",
        "CHECKPOINT",
    ] {
        let (msgs, status) = rw.simple_query(sql);
        assert_eq!(status, b'I');
        assert!(msgs.iter().all(|m| m.tag != b'E'), "{sql} failed: {msgs:?}");
    }

    // Startup attempt by `reader` to pass `-c default_transaction_read_only=off` fails with 42501.
    let startup_with_opts = |opt_key: &str, opt_val: &str| -> Result<(), String> {
        let tcp = TcpStream::connect(addr).expect("connect");
        tcp.set_nodelay(true).expect("nodelay");
        tcp.set_read_timeout(Some(Duration::from_secs(5)))
            .expect("timeout");
        let mut client = ExtClient {
            stream: TestStream::Plain(tcp),
            backend_key: None,
        };
        let mut payload = Vec::new();
        payload.extend_from_slice(&196_608_i32.to_be_bytes());
        payload.extend_from_slice(b"user\0reader\0database\0rizzdb\0");
        payload.extend_from_slice(opt_key.as_bytes());
        payload.push(0);
        payload.extend_from_slice(opt_val.as_bytes());
        payload.push(0);
        payload.push(0);
        let len = (payload.len() + 4) as i32;
        client.stream.write_all(&len.to_be_bytes()).expect("ok");
        client.stream.write_all(&payload).expect("ok");
        client.stream.flush().expect("ok");

        let mut bare = String::new();
        loop {
            let msg = client.read_msg().map_err(|e| e.to_string())?;
            match msg.tag {
                b'R' => {
                    let code = i32::from_be_bytes(msg.body[0..4].try_into().expect("ok"));
                    match code {
                        10 => {
                            bare = "n=reader,r=roStartupNonce12345".to_owned();
                            let cf = format!("n,,{bare}");
                            let mut b = Vec::new();
                            b.extend_from_slice(b"SCRAM-SHA-256\0");
                            b.extend_from_slice(&(cf.len() as i32).to_be_bytes());
                            b.extend_from_slice(cf.as_bytes());
                            client.send_msg(b'p', &b);
                            client.flush();
                        }
                        11 => {
                            let sf = std::str::from_utf8(&msg.body[4..]).expect("utf8");
                            let (cfin, _) = scram_compute_client_final(&bare, sf, "ro-secret-pw");
                            client.send_msg(b'p', cfin.as_bytes());
                            client.flush();
                        }
                        0 | 12 => {}
                        other => panic!("unexpected auth code {other}"),
                    }
                }
                b'E' => return Err(parse_error_code_and_msg(&msg.body)),
                b'Z' => return Ok(()),
                _ => {}
            }
        }
    };
    let err1 = startup_with_opts("options", "-c default_transaction_read_only=off")
        .expect_err("reader must not disable default_transaction_read_only via options");
    assert!(err1.starts_with("42501:"), "expected 42501, got {err1}");
    let err2 = startup_with_opts("default_transaction_read_only", "off")
        .expect_err("reader must not disable default_transaction_read_only via startup param");
    assert!(err2.starts_with("42501:"), "expected 42501, got {err2}");

    // Valid RO login succeeds and latches read-only invariants permanently.
    let mut ro = ExtClient::connect_plain(addr, "reader", Some("ro-secret-pw")).expect("ro login");

    let assert_single_cell = |c: &mut ExtClient, sql: &str, expected: &str| {
        let (msgs, status) = c.simple_query(sql);
        assert_eq!(status, b'I', "unexpected status for {sql}: {msgs:?}");
        let row = msgs
            .iter()
            .find(|m| m.tag == b'D')
            .unwrap_or_else(|| panic!("expected DataRow for {sql}: {msgs:?}"));
        let flen = i32::from_be_bytes(row.body[2..6].try_into().expect("flen")) as usize;
        let val = std::str::from_utf8(&row.body[6..6 + flen]).expect("utf8");
        assert_eq!(val, expected, "query {sql}");
    };

    assert_single_cell(&mut ro, "SHOW default_transaction_read_only", "on");
    assert_single_cell(&mut ro, "SHOW transaction_read_only", "on");
    assert_single_cell(&mut ro, "SHOW is_superuser", "off");
    assert_single_cell(&mut ro, "SELECT COUNT(*)::TEXT FROM items", "2");

    // Privilege escalation & maintenance attempts fail with 42501.
    for forbidden_sql in [
        "SET default_transaction_read_only = off",
        "SET transaction_read_only = off",
        "SET SESSION CHARACTERISTICS AS TRANSACTION READ WRITE",
        "BEGIN READ WRITE",
        "CHECKPOINT",
        "COMPACT TABLE items",
        "VERIFY DATABASE",
        "BACKUP TO 'ro_snap'",
    ] {
        let (msgs, status) = ro.simple_query(forbidden_sql);
        assert_eq!(status, b'I', "session left in txn after {forbidden_sql}");
        let err = msgs
            .iter()
            .find(|m| m.tag == b'E')
            .map(|m| parse_error_code_and_msg(&m.body))
            .unwrap_or_else(|| panic!("expected 42501 for {forbidden_sql}, got {msgs:?}"));
        assert!(
            err.starts_with("42501:"),
            "expected 42501 for {forbidden_sql}, got {err}"
        );
    }

    // Inside `BEGIN`, `SET TRANSACTION READ WRITE` / `SET LOCAL transaction_read_only = off` also fail with 42501.
    let (_, st) = ro.simple_query("BEGIN");
    assert_eq!(st, b'T');
    let (msgs, st) = ro.simple_query("SET TRANSACTION READ WRITE");
    assert_eq!(st, b'E');
    let err = parse_error_code_and_msg(&msgs.iter().find(|m| m.tag == b'E').expect("err").body);
    assert!(err.starts_with("42501:"), "got {err}");
    let (_, st) = ro.simple_query("ROLLBACK");
    assert_eq!(st, b'I');

    // `RESET ALL` and `DISCARD ALL` preserve `default_transaction_read_only = on` and `is_superuser = off`.
    let (msgs, _) = ro.simple_query("SET TimeZone = 'Asia/Tokyo'");
    assert!(msgs.iter().all(|m| m.tag != b'E'));
    let (msgs, _) = ro.simple_query("RESET ALL");
    assert!(msgs.iter().all(|m| m.tag != b'E'));
    assert_single_cell(&mut ro, "SHOW default_transaction_read_only", "on");
    let (msgs, _) = ro.simple_query("DISCARD ALL");
    assert!(msgs.iter().all(|m| m.tag != b'E'));
    assert_single_cell(&mut ro, "SHOW default_transaction_read_only", "on");
    assert_single_cell(&mut ro, "SHOW is_superuser", "off");

    // All DML, DDL, ANALYZE, locking SELECT, COPY FROM STDIN, and sequence mutations fail with 25006.
    for write_sql in [
        "INSERT INTO items VALUES (3, 'gamma')",
        "UPDATE items SET v = 'pwn' WHERE id = 1",
        "DELETE FROM items WHERE id = 1",
        "CREATE TABLE pwn (id INT PRIMARY KEY)",
        "ALTER TABLE items ADD COLUMN extra INT",
        "DROP TABLE items",
        "TRUNCATE TABLE items",
        "ANALYZE items",
        "SELECT * FROM items WHERE id = 1 FOR UPDATE",
        "SELECT * FROM items WHERE id = 1 FOR SHARE",
        "SELECT nextval('s1')",
        "SELECT setval('s1', 99)",
        "COPY items FROM STDIN",
    ] {
        let (msgs, status) = ro.simple_query(write_sql);
        assert_eq!(status, b'I', "unexpected status after {write_sql}");
        let err = msgs
            .iter()
            .find(|m| m.tag == b'E')
            .map(|m| parse_error_code_and_msg(&m.body))
            .unwrap_or_else(|| panic!("expected 25006 for {write_sql}, got {msgs:?}"));
        assert!(
            err.starts_with("25006:"),
            "expected 25006 for {write_sql}, got {err}"
        );
    }

    // Verify zero rows or sequence values were mutated.
    assert_single_cell(&mut rw, "SELECT COUNT(*)::TEXT FROM items", "2");
    assert_single_cell(&mut rw, "SELECT nextval('s1')::TEXT", "10");

    // Even on a read-write session with `--allow-maintenance`, setting
    // `default_transaction_read_only = on` rejects maintenance commands with 25006.
    let (msgs, _) = rw.simple_query("SET default_transaction_read_only = on");
    assert!(msgs.iter().all(|m| m.tag != b'E'));
    for maint_sql in [
        "CHECKPOINT",
        "COMPACT TABLE items",
        "VERIFY DATABASE",
        "BACKUP TO 'ro_fallback_snap'",
    ] {
        let (msgs, status) = rw.simple_query(maint_sql);
        assert_eq!(status, b'I');
        let err = msgs
            .iter()
            .find(|m| m.tag == b'E')
            .map(|m| parse_error_code_and_msg(&m.body))
            .unwrap_or_else(|| panic!("expected 25006 for {maint_sql}, got {msgs:?}"));
        assert!(
            err.starts_with("25006:"),
            "expected 25006 for {maint_sql}, got {err}"
        );
    }

    ro.terminate();
    rw.terminate();
    handle.shutdown().expect("shutdown");
}

#[test]
fn extended_query_parse_rejects_multi_statement_strings() {
    let db = Database::in_memory().expect("db");
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            ..Default::default()
        },
    )
    .expect("server");
    let mut c = ExtClient::connect_plain(handle.local_addr(), "rizz", None).expect("connect");
    let (msgs, _) = c.simple_query("CREATE TABLE multi_guard (id INT PRIMARY KEY)");
    assert!(msgs.iter().all(|m| m.tag != b'E'));

    for bad_sql in [
        "SELECT 1; SELECT 2",
        "SHOW TimeZone; DROP TABLE multi_guard",
        "SET application_name = 'ok'; DELETE FROM multi_guard",
        "BEGIN; COMMIT; SELECT 1",
    ] {
        c.send_parse("", bad_sql, &[]);
        c.send_msg(b'S', &[]);
        c.flush();
        let (msgs, status) = c.read_until_ready();
        assert_eq!(status, b'I');
        let err = msgs
            .iter()
            .find(|m| m.tag == b'E')
            .map(|m| parse_error_code_and_msg(&m.body))
            .unwrap_or_else(|| panic!("expected 42601 for {bad_sql}, got {msgs:?}"));
        assert!(
            err.starts_with("42601:"),
            "expected 42601 for {bad_sql}, got {err}"
        );
    }

    // Single statement with semicolons inside quotes/comments and trailing semicolon still parses.
    for ok_sql in [
        "SELECT 'a;b' AS s;",
        "; /* leading;comment */ SHOW TimeZone ; -- trailing;comment",
    ] {
        c.send_parse("", ok_sql, &[]);
        c.send_bind("", "", &[], &[], &[]);
        c.send_execute("", 0);
        c.send_msg(b'S', &[]);
        c.flush();
        let (msgs, status) = c.read_until_ready();
        assert_eq!(status, b'I');
        assert!(
            msgs.iter().all(|m| m.tag != b'E'),
            "{ok_sql} failed unexpectedly: {msgs:?}"
        );
    }

    // Table must remain untouched.
    let (msgs, _) = c.simple_query("SELECT COUNT(*) FROM multi_guard");
    assert!(msgs.iter().all(|m| m.tag != b'E'));

    c.terminate();
    handle.shutdown().expect("shutdown");
}

#[test]
fn reset_transaction_read_only_rejected_and_bind_env_key_invalidates_all_caches() {
    fn assert_single_cell(c: &mut ExtClient, sql: &str, expected: &str) {
        let (msgs, _) = c.simple_query(sql);
        assert!(
            msgs.iter().all(|m| m.tag != b'E'),
            "unexpected error for {sql}: {msgs:?}"
        );
        let row = msgs
            .iter()
            .find(|m| m.tag == b'D')
            .map(|m| parse_data_row(&m.body))
            .unwrap_or_else(|| panic!("expected DataRow for {sql}, got {msgs:?}"));
        assert_eq!(row, vec![Some(expected.as_bytes().to_vec())], "for {sql}");
    }

    let db = Database::in_memory().expect("db");
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            ..Default::default()
        },
    )
    .expect("server");
    let mut c = ExtClient::connect_plain(handle.local_addr(), "rizz", None).expect("connect");

    let (msgs, _) = c.simple_query(
        "CREATE TABLE ro_t (id INT PRIMARY KEY); \
         CREATE SEQUENCE ro_seq START 1; \
         CREATE TABLE tz_cache (id INT PRIMARY KEY, ts TIMESTAMPTZ NOT NULL);",
    );
    assert!(msgs.iter().all(|m| m.tag != b'E'), "{msgs:?}");

    // 1. `BEGIN READ ONLY`: `RESET transaction_read_only` and `SET transaction_read_only = DEFAULT`
    //    both fail with 0A000 (`GUC_NO_RESET`); `RESET ALL` skips `transaction_read_only`
    //    (`GUC_NO_RESET_ALL`), keeping writes and sequences blocked with 25006.
    for cmd in [
        "RESET transaction_read_only",
        "SET transaction_read_only = DEFAULT",
    ] {
        let (msgs, status) = c.simple_query("BEGIN READ ONLY");
        assert_eq!(status, b'T');
        assert!(msgs.iter().all(|m| m.tag != b'E'));
        let (msgs, status) = c.simple_query(cmd);
        assert_eq!(status, b'E');
        let err = msgs
            .iter()
            .find(|m| m.tag == b'E')
            .map(|m| parse_error_code_and_msg(&m.body))
            .unwrap_or_else(|| panic!("expected 0A000 for {cmd}"));
        assert!(
            err.starts_with("0A000:"),
            "expected 0A000 for {cmd}, got {err}"
        );
        let (_, status) = c.simple_query("ROLLBACK");
        assert_eq!(status, b'I');
    }

    let (_, status) = c.simple_query("BEGIN READ ONLY");
    assert_eq!(status, b'T');
    let (msgs, status) = c.simple_query("RESET ALL");
    assert_eq!(status, b'T');
    assert!(msgs.iter().all(|m| m.tag != b'E'), "{msgs:?}");
    assert_single_cell(&mut c, "SHOW transaction_read_only", "on");
    for blocked in [
        "INSERT INTO ro_t VALUES (1)",
        "SELECT nextval('ro_seq')",
        "SELECT setval('ro_seq', 42)",
    ] {
        let (msgs, status) = c.simple_query(blocked);
        assert_eq!(status, b'E');
        let err = msgs
            .iter()
            .find(|m| m.tag == b'E')
            .map(|m| parse_error_code_and_msg(&m.body))
            .unwrap_or_else(|| panic!("expected 25006 for {blocked}"));
        assert!(
            err.starts_with("25006:"),
            "expected 25006 for {blocked}, got {err}"
        );
        let (_, status) = c.simple_query("ROLLBACK");
        assert_eq!(status, b'I');
        let (_, status) = c.simple_query("BEGIN READ ONLY");
        assert_eq!(status, b'T');
        let (_, status) = c.simple_query("RESET ALL");
        assert_eq!(status, b'T');
    }
    let (_, status) = c.simple_query("ROLLBACK");
    assert_eq!(status, b'I');

    // 2. `BEGIN READ WRITE; SELECT 1; SET TRANSACTION READ ONLY; RESET ALL` must NOT reopen writes.
    let (_, status) = c.simple_query("BEGIN READ WRITE");
    assert_eq!(status, b'T');
    assert_single_cell(&mut c, "SELECT 1::TEXT", "1");
    let (msgs, status) = c.simple_query("SET TRANSACTION READ ONLY");
    assert_eq!(status, b'T');
    assert!(msgs.iter().all(|m| m.tag != b'E'));
    let (msgs, status) = c.simple_query("RESET ALL");
    assert_eq!(status, b'T');
    assert!(msgs.iter().all(|m| m.tag != b'E'));
    assert_single_cell(&mut c, "SHOW transaction_read_only", "on");
    let (msgs, status) = c.simple_query("INSERT INTO ro_t VALUES (9)");
    assert_eq!(status, b'E');
    let err = msgs
        .iter()
        .find(|m| m.tag == b'E')
        .map(|m| parse_error_code_and_msg(&m.body))
        .expect("expected 25006");
    assert!(err.starts_with("25006:"), "got {err}");
    let (_, status) = c.simple_query("ROLLBACK");
    assert_eq!(status, b'I');

    // 2b. `BEGIN READ WRITE; SELECT 1; SET TRANSACTION READ ONLY` must also reject
    //     `COPY (SELECT * FROM ro_t FOR UPDATE) TO STDOUT` with 25006.
    let (msgs, _) = c.simple_query("INSERT INTO ro_t VALUES (1)");
    assert!(msgs.iter().all(|m| m.tag != b'E'), "{msgs:?}");
    let (_, status) = c.simple_query("BEGIN READ WRITE");
    assert_eq!(status, b'T');
    assert_single_cell(&mut c, "SELECT 1::TEXT", "1");
    let (msgs, status) = c.simple_query("SET TRANSACTION READ ONLY");
    assert_eq!(status, b'T');
    assert!(msgs.iter().all(|m| m.tag != b'E'));
    let (msgs, status) = c.simple_query("COPY (SELECT * FROM ro_t FOR UPDATE) TO STDOUT");
    assert_eq!(status, b'E');
    let err = msgs
        .iter()
        .find(|m| m.tag == b'E')
        .map(|m| parse_error_code_and_msg(&m.body))
        .expect("expected 25006 on COPY FOR UPDATE");
    assert!(err.starts_with("25006:"), "got {err}");
    let (_, status) = c.simple_query("ROLLBACK");
    assert_eq!(status, b'I');

    // 2c. Casting an enum value via `::regtype` / `::regclass` must resolve the real label,
    //     never fabricating `"enum(id:ord)"`.
    let (msgs, _) = c.simple_query("CREATE TYPE reg_mood AS ENUM ('happy')");
    assert!(msgs.iter().all(|m| m.tag != b'E'), "{msgs:?}");
    assert_single_cell(&mut c, "SELECT ('happy'::reg_mood)::regtype", "happy");
    assert_single_cell(&mut c, "SELECT ('happy'::reg_mood)::regclass", "happy");

    // 3. `SET TimeZone` must invalidate `WriteMemo`, `Memo`, `PlanCache`, `WriteShapeCache`, and
    //    Extended Query `cached_desc`.
    let (msgs, _) = c.simple_query(
        "SET TimeZone = 'UTC'; \
         PREPARE ins_tz(INT) AS INSERT INTO tz_cache VALUES ($1, TIMESTAMPTZ '2026-01-01 12:00:00'); \
         EXECUTE ins_tz(1); \
         SET TimeZone = 'Asia/Tokyo'; \
         EXECUTE ins_tz(2);",
    );
    assert!(msgs.iter().all(|m| m.tag != b'E'), "{msgs:?}");

    // Unprepared UPDATE (`WriteShapeCache`) under UTC vs Asia/Tokyo.
    let (msgs, _) = c.simple_query(
        "INSERT INTO tz_cache VALUES (3, '2020-01-01 00:00:00+00'), (4, '2020-01-01 00:00:00+00'); \
         SET TimeZone = 'UTC'; \
         UPDATE tz_cache SET ts = TIMESTAMPTZ '2026-06-01 12:00:00' WHERE id = 3; \
         SET TimeZone = 'Asia/Tokyo'; \
         UPDATE tz_cache SET ts = TIMESTAMPTZ '2026-06-01 12:00:00' WHERE id = 4;",
    );
    assert!(msgs.iter().all(|m| m.tag != b'E'), "{msgs:?}");

    let (msgs, _) = c.simple_query("SET TimeZone = 'UTC'");
    assert!(msgs.iter().all(|m| m.tag != b'E'));
    assert_single_cell(
        &mut c,
        "SELECT ts::text FROM tz_cache WHERE id = 1",
        "2026-01-01 12:00:00+00",
    );
    assert_single_cell(
        &mut c,
        "SELECT ts::text FROM tz_cache WHERE id = 2",
        "2026-01-01 03:00:00+00",
    );
    assert_single_cell(
        &mut c,
        "SELECT ts::text FROM tz_cache WHERE id = 3",
        "2026-06-01 12:00:00+00",
    );
    assert_single_cell(
        &mut c,
        "SELECT ts::text FROM tz_cache WHERE id = 4",
        "2026-06-01 03:00:00+00",
    );

    // Prepared SELECT (`Memo` + `PlanCache`) under UTC vs Asia/Tokyo.
    let (msgs, _) = c.simple_query(
        "PREPARE sel_tz(INT) AS SELECT id::text FROM tz_cache WHERE ts = TIMESTAMPTZ '2026-01-01 12:00:00' AND id = $1;",
    );
    assert!(msgs.iter().all(|m| m.tag != b'E'), "{msgs:?}");
    assert_single_cell(&mut c, "EXECUTE sel_tz(1)", "1");
    let (msgs, _) = c.simple_query("SET TimeZone = 'Asia/Tokyo'");
    assert!(msgs.iter().all(|m| m.tag != b'E'));
    assert_single_cell(&mut c, "EXECUTE sel_tz(2)", "2");

    c.terminate();
    handle.shutdown().expect("shutdown");
}

#[test]
fn binary_interval_oid_1186_with_months_decodes_as_native_interval() {
    let db = Database::in_memory().expect("db");
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            ..Default::default()
        },
    )
    .expect("server");
    let mut c = ExtClient::connect_plain(handle.local_addr(), "rizz", None).expect("connect");

    // 16-byte PostgreSQL binary interval: micros (8B BE) | days (4B BE) | months (4B BE).
    // 1 year 2 months (14 mons), 3 days, 04:05:06.123456 (14_706_123_456 us).
    let micros: i64 = (4 * 3600 + 5 * 60 + 6) * 1_000_000 + 123_456;
    let days: i32 = 3;
    let months: i32 = 14;
    let mut iv_bin = Vec::with_capacity(16);
    iv_bin.extend_from_slice(&micros.to_be_bytes());
    iv_bin.extend_from_slice(&days.to_be_bytes());
    iv_bin.extend_from_slice(&months.to_be_bytes());

    c.send_parse("iv_q", "SELECT $1, pg_typeof($1)::text", &[1186]);
    c.send_bind("", "iv_q", &[1], &[Some(iv_bin.as_slice())], &[0, 0]);
    c.send_execute("", 0);
    c.send_sync();
    let (msgs, status) = c.read_until_ready();
    assert_eq!(status, b'I');
    assert!(
        msgs.iter().all(|m| m.tag != b'E'),
        "unexpected error on binary INTERVAL with months: {msgs:?}"
    );
    let rows: Vec<_> = msgs
        .iter()
        .filter(|m| m.tag == b'D')
        .map(|m| parse_data_row(&m.body))
        .collect();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0][0].as_deref().map(|b| String::from_utf8_lossy(b)),
        Some(std::borrow::Cow::Borrowed(
            "1 year 2 mons 3 days 04:05:06.123456"
        ))
    );
    assert_eq!(
        rows[0][1].as_deref().map(|b| String::from_utf8_lossy(b)),
        Some(std::borrow::Cow::Borrowed("interval"))
    );

    c.terminate();
    handle.shutdown().expect("shutdown");
}

#[test]
fn describe_portal_without_describe_statement_records_result_shape_and_rejects_ddl_drift() {
    let db = Database::in_memory().expect("db");
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            ..Default::default()
        },
    )
    .expect("server");
    let mut c = ExtClient::connect_plain(handle.local_addr(), "rizz", None).expect("connect");

    let (msgs, status) = c.simple_query("CREATE TABLE dp_t (id INT PRIMARY KEY, v INT)");
    assert_eq!(status, b'I');
    assert!(msgs.iter().all(|m| m.tag != b'E'));

    // Parse -> Bind -> Describe('P') (NO Describe('S')!) -> Execute.
    c.send_parse("dp_s", "SELECT id, v FROM dp_t", &[]);
    c.send_bind("dp_p", "dp_s", &[], &[], &[0, 0]);
    c.send_describe(b'P', "dp_p");
    c.send_execute("dp_p", 0);
    c.send_sync();
    let (msgs, status) = c.read_until_ready();
    assert_eq!(status, b'I');
    assert!(
        msgs.iter().any(|m| m.tag == b'T'),
        "expected RowDescription"
    );
    assert!(msgs.iter().all(|m| m.tag != b'E'), "{msgs:?}");

    // Alter column type so result shape changes from (int4, int4) to (int4, text).
    let (msgs, status) = c.simple_query("ALTER TABLE dp_t ALTER COLUMN v TYPE TEXT");
    assert_eq!(status, b'I');
    assert!(msgs.iter().all(|m| m.tag != b'E'), "{msgs:?}");

    // Re-binding the statement must detect the shape change recorded by Describe('P').
    c.send_bind("dp_p2", "dp_s", &[], &[], &[0, 0]);
    c.send_execute("dp_p2", 0);
    c.send_sync();
    let (msgs, status) = c.read_until_ready();
    assert_eq!(status, b'I');
    let err = msgs
        .iter()
        .find(|m| m.tag == b'E')
        .expect("expected cached plan result type error after DDL drift");
    let err_str = String::from_utf8_lossy(&err.body);
    assert!(
        err_str.contains("cached plan must not change result type"),
        "unexpected error: {err_str}"
    );

    c.terminate();
    handle.shutdown().expect("shutdown");
}

#[test]
fn failed_begin_read_write_in_implicit_ro_txn_does_not_strand_session_in_aborted_state() {
    let db = Database::in_memory().expect("db");
    let handle = Server::start(
        db,
        ServerConfig {
            listen_addr: "127.0.0.1:0".to_owned(),
            ..Default::default()
        },
    )
    .expect("server");
    let mut c = ExtClient::connect_plain(handle.local_addr(), "rizz", None).expect("connect");

    let (msgs, status) = c.simple_query("SET default_transaction_read_only = on");
    assert_eq!(status, b'I');
    assert!(msgs.iter().all(|m| m.tag != b'E'), "{msgs:?}");

    // In a multi-statement Simple Query, `SELECT 1` opens an implicit read-only transaction and
    // marks its snapshot used; `BEGIN READ WRITE` must fail with 25001 BEFORE promoting the
    // session to Explicit, so the implicit transaction cleans up and returns ReadyForQuery('I')
    // rather than stranding the session in 'E'.
    let (msgs, status) = c.simple_query("SELECT 1; BEGIN READ WRITE;");
    let err = msgs
        .iter()
        .find(|m| m.tag == b'E')
        .expect("expected 25001 error for BEGIN READ WRITE after implicit RO query");
    let err_str = String::from_utf8_lossy(&err.body);
    assert!(err_str.contains("25001"), "expected 25001, got {err_str}");
    assert_eq!(
        status, b'I',
        "failed BEGIN READ WRITE in implicit txn must return to Idle ('I'), not stranded in 'E'"
    );

    // Follow-up query must execute normally without needing ROLLBACK.
    let (msgs, status) = c.simple_query("SELECT 42");
    assert_eq!(status, b'I');
    assert!(msgs.iter().all(|m| m.tag != b'E'), "{msgs:?}");

    c.terminate();
    handle.shutdown().expect("shutdown");
}
