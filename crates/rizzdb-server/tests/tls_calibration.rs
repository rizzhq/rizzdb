//! `CountingAlloc` calibration oracle for `TrackedTlsConn` (`ADR-0113`).
//!
//! Measures the real per-connection live heap footprint of `rustls::ServerConnection` via
//! `(live(400) - live(100)) / 300` (eliminating one-time global crypto/config initialization noise),
//! both freshly constructed and after a real TLS 1.3 handshake + application-data exchange,
//! verifying that `TLS_CONN_ESTIMATED_BYTES` tracks actual live heap within `[0.80x, 1.35x]`,
//! rejects over-budget connections before allocating, and releases 100% on `Drop`.

#![cfg(feature = "tls")]

use std::alloc::System;
use std::io::{Read, Write};
use std::process::Command;
use std::sync::Arc;

use rizzdb_core::{CountingAlloc, Error, MemoryClass, MemoryManager};
use rizzdb_server::{TLS_CONN_ESTIMATED_BYTES, TrackedTlsConn};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, pem::PemObject};
use rustls::{ClientConfig, ClientConnection, RootCertStore, ServerConfig};

#[global_allocator]
static ALLOC: CountingAlloc<System> = CountingAlloc::new();

#[allow(clippy::disallowed_methods)]
fn build_test_tls_configs() -> (Arc<ServerConfig>, Arc<ClientConfig>) {
    let dir = tempfile::tempdir().expect("tempdir");
    let ca_key = dir.path().join("ca.key");
    let ca_cert = dir.path().join("ca.crt");
    let srv_key = dir.path().join("srv.key");
    let srv_csr = dir.path().join("srv.csr");
    let srv_cert = dir.path().join("srv.crt");
    let ext = dir.path().join("srv.ext");
    std::fs::write(
        &ext,
        "basicConstraints=CA:FALSE\nkeyUsage=digitalSignature,keyEncipherment\nextendedKeyUsage=serverAuth\nsubjectAltName=DNS:localhost\n",
    )
    .expect("write ext");

    let run = |args: &[&str]| {
        let out = Command::new("openssl")
            .args(args)
            .output()
            .expect("openssl");
        assert!(
            out.status.success(),
            "openssl {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run(&[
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
        "/CN=RizzDB Calibration CA",
        "-addext",
        "basicConstraints=critical,CA:TRUE",
        "-addext",
        "keyUsage=critical,keyCertSign,cRLSign",
    ]);
    run(&[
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
    run(&[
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
        ext.to_str().expect("ok"),
    ]);

    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(&srv_cert)
        .expect("cert iter")
        .collect::<Result<Vec<_>, _>>()
        .expect("parse certs");
    let key = PrivateKeyDer::from_pem_file(&srv_key).expect("parse key");
    let srv_cfg = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .expect("server config");

    let mut roots = RootCertStore::empty();
    for ca in CertificateDer::pem_file_iter(&ca_cert).expect("ca iter") {
        roots.add(ca.expect("ca cert")).expect("add root");
    }
    let cli_cfg = ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();

    (Arc::new(srv_cfg), Arc::new(cli_cfg))
}

fn complete_handshake(server: &mut TrackedTlsConn, client: &mut ClientConnection) {
    let mut wire = Vec::with_capacity(4096);
    while server.is_handshaking() || client.is_handshaking() {
        while client.wants_write() {
            wire.clear();
            client.write_tls(&mut wire).expect("client write_tls");
            let mut cursor = wire.as_slice();
            server.read_tls(&mut cursor).expect("server read_tls");
            server.process_new_packets().expect("server process");
        }
        while server.wants_write() {
            wire.clear();
            server.write_tls(&mut wire).expect("server write_tls");
            let mut cursor = wire.as_slice();
            client.read_tls(&mut cursor).expect("client read_tls");
            client.process_new_packets().expect("client process");
        }
    }
    // Exchange one small application record so send/recv TLS buffers are initialized to steady state.
    client.writer().write_all(b"SELECT 1;").expect("cli write");
    wire.clear();
    client.write_tls(&mut wire).expect("cli write_tls");
    let mut cursor = wire.as_slice();
    server.read_tls(&mut cursor).expect("srv read_tls");
    server.process_new_packets().expect("srv process");
    let mut plain = [0u8; 32];
    let n = server.reader().read(&mut plain).expect("srv read");
    assert_eq!(&plain[..n], b"SELECT 1;");

    server.writer().write_all(b"1").expect("srv write");
    wire.clear();
    server.write_tls(&mut wire).expect("srv write_tls");
    let mut cursor = wire.as_slice();
    client.read_tls(&mut cursor).expect("cli read_tls");
    client.process_new_packets().expect("cli process");
    let n = client.reader().read(&mut plain).expect("cli read");
    assert_eq!(&plain[..n], b"1");
}

#[test]
fn tracked_tls_conn_calibration_and_budget_enforcement() {
    let (srv_cfg, cli_cfg) = build_test_tls_configs();
    let mem = MemoryManager::new(256 << 20);

    // 1. Freshly constructed connections: (live(400) - live(100)) / 300.
    let mut fresh: Vec<TrackedTlsConn> = Vec::with_capacity(400);
    for _ in 0..100 {
        fresh.push(TrackedTlsConn::try_new(Arc::clone(&srv_cfg), Arc::clone(&mem)).expect("ok"));
    }
    let live_100_fresh = ALLOC.live();
    for _ in 100..400 {
        fresh.push(TrackedTlsConn::try_new(Arc::clone(&srv_cfg), Arc::clone(&mem)).expect("ok"));
    }
    let live_400_fresh = ALLOC.live();
    let fresh_per_conn = live_400_fresh.saturating_sub(live_100_fresh) as f64 / 300.0;
    assert_eq!(mem.used(MemoryClass::Query), 400 * TLS_CONN_ESTIMATED_BYTES);
    drop(fresh);
    assert_eq!(
        mem.used(MemoryClass::Query),
        0,
        "dropping TrackedTlsConn must release 100% of tracked bytes"
    );

    // 2. Steady-state post-handshake connections (after TLS 1.3 handshake + query exchange,
    //    dropping ClientConnection so only server-side TrackedTlsConn live heap is measured).
    let mut active: Vec<TrackedTlsConn> = Vec::with_capacity(400);
    for _ in 0..100 {
        let mut srv = TrackedTlsConn::try_new(Arc::clone(&srv_cfg), Arc::clone(&mem)).expect("ok");
        let mut cli = ClientConnection::new(
            Arc::clone(&cli_cfg),
            ServerName::try_from("localhost").expect("ok"),
        )
        .expect("ok");
        complete_handshake(&mut srv, &mut cli);
        drop(cli);
        active.push(srv);
    }
    let live_100_active = ALLOC.live();
    for _ in 100..400 {
        let mut srv = TrackedTlsConn::try_new(Arc::clone(&srv_cfg), Arc::clone(&mem)).expect("ok");
        let mut cli = ClientConnection::new(
            Arc::clone(&cli_cfg),
            ServerName::try_from("localhost").expect("ok"),
        )
        .expect("ok");
        complete_handshake(&mut srv, &mut cli);
        drop(cli);
        active.push(srv);
    }
    let live_400_active = ALLOC.live();
    let active_per_conn = live_400_active.saturating_sub(live_100_active) as f64 / 300.0;

    let ratio_fresh = TLS_CONN_ESTIMATED_BYTES as f64 / fresh_per_conn;
    let ratio_active = TLS_CONN_ESTIMATED_BYTES as f64 / active_per_conn;
    eprintln!(
        "tls calibration: est={TLS_CONN_ESTIMATED_BYTES} fresh_per_conn={fresh_per_conn:.1} ({ratio_fresh:.3}x) active_per_conn={active_per_conn:.1} ({ratio_active:.3}x)"
    );
    assert!(
        (0.80..=1.35).contains(&ratio_active),
        "post-handshake TrackedTlsConn ratio {ratio_active:.3}x out of [0.80x, 1.35x] \
         (est={TLS_CONN_ESTIMATED_BYTES}, actual={active_per_conn:.1})"
    );
    assert_eq!(mem.used(MemoryClass::Query), 400 * TLS_CONN_ESTIMATED_BYTES);
    drop(active);
    assert_eq!(mem.used(MemoryClass::Query), 0);

    // 3. Budget enforcement: tight MemoryManager rejects before constructing ServerConnection.
    // Query share is 12.5% of total_budget -> 32 KiB total gives 4 KiB Query share, which fits
    // zero TLS connections when TLS_CONN_ESTIMATED_BYTES > 4 KiB (or test exact cap).
    let tight = MemoryManager::new(TLS_CONN_ESTIMATED_BYTES * 8); // Query share == 1 connection
    let c1 = TrackedTlsConn::try_new(Arc::clone(&srv_cfg), Arc::clone(&tight)).expect("ok");
    assert_eq!(c1.charged_bytes(), TLS_CONN_ESTIMATED_BYTES);
    let live_before_reject = ALLOC.live();
    let err = TrackedTlsConn::try_new(Arc::clone(&srv_cfg), Arc::clone(&tight)).unwrap_err();
    assert!(matches!(err, Error::MemoryBudgetExceeded { .. }), "{err:?}");
    assert_eq!(tight.used(MemoryClass::Query), TLS_CONN_ESTIMATED_BYTES);
    assert_eq!(
        ALLOC.live(),
        live_before_reject,
        "rejected TrackedTlsConn must not allocate ServerConnection"
    );
    drop(c1);
    assert_eq!(tight.used(MemoryClass::Query), 0);
}
