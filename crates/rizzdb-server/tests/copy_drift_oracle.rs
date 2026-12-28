//! Live `pgwire` `COPY FROM STDIN` `N`-vs-`4N` Drift Coverage Oracle (`ADR-0113`).
//!
//! Runs in its own process under `CountingAlloc<System>` to verify that bulk `COPY` over real
//! `pgwire` tracks at least `0.75x` of actual heap growth (`delta_tracked >= 0.75 * delta_actual`)
//! and releases `MemoryClass::Query` and `MemoryClass::TxnSpill` back to `0` on completion.

#![allow(clippy::unwrap_used, clippy::disallowed_methods)]

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

use rizzdb::{Database, DatabaseConfig, StorageKind};
use rizzdb_core::{CountingAlloc, MemoryClass};
use rizzdb_server::{Server, ServerConfig};

#[global_allocator]
static ALLOC: CountingAlloc<std::alloc::System> = CountingAlloc::new();

const MIN_TRACKED_RATIO: f64 = 0.75;

#[test]
fn copy_from_stdin_pgwire_n_vs_4n_drift_oracle() {
    let measure_copy = |n: usize| -> (u64, u64) {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::create_with(
            dir.path(),
            DatabaseConfig {
                storage: StorageKind::Row,
                workers: 0,
                memory_budget: Some(128 * 1024 * 1024),
                ..Default::default()
            },
        )
        .unwrap();
        db.execute("CREATE TABLE cp_t (id INT PRIMARY KEY, body TEXT NOT NULL)")
            .unwrap();
        let mgr = db.engine_arc().memory_manager();
        let handle = Server::start(
            db,
            ServerConfig {
                listen_addr: "127.0.0.1:0".to_owned(),
                ..Default::default()
            },
        )
        .unwrap();

        let mut s = TcpStream::connect(handle.local_addr()).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
        let mut startup = Vec::new();
        startup.extend_from_slice(&196_608_i32.to_be_bytes());
        startup.extend_from_slice(b"user\0postgres\0database\0rizzdb\0\0");
        let slen = i32::try_from(startup.len() + 4).unwrap();
        s.write_all(&slen.to_be_bytes()).unwrap();
        s.write_all(&startup).unwrap();
        s.flush().unwrap();
        let read_tag = |stream: &mut TcpStream| -> u8 {
            let mut hdr = [0u8; 5];
            stream.read_exact(&mut hdr).unwrap();
            let len = i32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
            let mut body = vec![0u8; len.saturating_sub(4)];
            stream.read_exact(&mut body).unwrap();
            hdr[0]
        };
        while read_tag(&mut s) != b'Z' {}

        // Pre-build TSV payload before taking CountingAlloc baseline so client buffer isn't
        // charged to the server measurement.
        let pad = "c".repeat(512);
        let mut tsv = Vec::with_capacity(n * 540);
        for i in 0..n {
            let _ = writeln!(tsv, "{i}\tcp-{i:05}-{pad}");
        }

        let base_tracked = mgr.total_used();
        let base_live = ALLOC.live();
        let q = b"COPY cp_t FROM STDIN\0";
        let qlen = i32::try_from(q.len() + 4).unwrap();
        s.write_all(b"Q").unwrap();
        s.write_all(&qlen.to_be_bytes()).unwrap();
        s.write_all(q).unwrap();
        s.flush().unwrap();
        assert_eq!(read_tag(&mut s), b'G');
        for chunk in tsv.chunks(16 * 1024) {
            let clen = i32::try_from(chunk.len() + 4).unwrap();
            s.write_all(b"d").unwrap();
            s.write_all(&clen.to_be_bytes()).unwrap();
            s.write_all(chunk).unwrap();
        }
        s.write_all(&[b'c', 0, 0, 0, 4]).unwrap();
        s.flush().unwrap();
        while read_tag(&mut s) != b'Z' {}

        let actual = ALLOC.live().saturating_sub(base_live) as u64;
        let tracked = mgr.total_used().saturating_sub(base_tracked);
        assert_eq!(mgr.used(MemoryClass::Query), 0, "COPY leaked Query bytes");
        assert_eq!(
            mgr.used(MemoryClass::TxnSpill),
            0,
            "COPY leaked TxnSpill bytes"
        );
        drop(s);
        handle.shutdown().unwrap();
        (actual, tracked)
    };

    let _ = measure_copy(100);
    let (a_n, t_n) = measure_copy(250);
    let (a_4n, t_4n) = measure_copy(1_000);
    let delta_actual = a_4n.saturating_sub(a_n);
    let delta_tracked = t_4n.saturating_sub(t_n);
    assert!(
        delta_actual > 0,
        "expected positive delta_actual (a_n={a_n}, a_4n={a_4n})"
    );
    let ratio = delta_tracked as f64 / delta_actual as f64;
    assert!(
        ratio >= MIN_TRACKED_RATIO,
        "copy_from_stdin_pgwire drift blind spot: {ratio:.3}x < {MIN_TRACKED_RATIO:.2}x \
         (delta_tracked={delta_tracked}, delta_actual={delta_actual})"
    );
}
