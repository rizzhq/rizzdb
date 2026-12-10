//! Standalone HTTP/1.1 server binary for `rizzdb-events`.
//!
//! Usage:
//! `rizzdb-events-server --dir /tmp/events-db --addr 127.0.0.1:8080 [--durability sync|async] [--max-cached N]`

use std::path::PathBuf;
use std::sync::Arc;

use rizzdb_events::EventStore;
use rizzdb_events::http::EventHttpServer;
use rizzdb_log::StdVfs;
use rizzdb_txn::{Durability, Engine, EngineConfig, Maintenance, RowStorage};

#[allow(clippy::disallowed_methods)] // standalone CLI server outside deterministic simulation
fn main() {
    let mut addr = "127.0.0.1:8080".to_owned();
    let mut dir = PathBuf::from("rizzdb-events.db");
    let mut table = "events".to_owned();
    let mut durability = Durability::Sync;
    let mut max_cached: Option<usize> = None;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--addr" => addr = args.next().expect("missing --addr value"),
            "--dir" => dir = PathBuf::from(args.next().expect("missing --dir value")),
            "--table" => table = args.next().expect("missing --table value"),
            "--durability" => {
                durability = match args.next().expect("missing --durability value").as_str() {
                    "sync" => Durability::Sync,
                    "async" => Durability::Async,
                    other => panic!("unknown --durability {other:?} (expected sync|async)"),
                };
            }
            "--max-cached" => {
                max_cached = Some(
                    args.next()
                        .expect("missing --max-cached value")
                        .parse()
                        .expect("invalid --max-cached"),
                );
            }
            "-h" | "--help" => {
                println!(
                    "Usage: rizzdb-events-server [--addr 127.0.0.1:8080] [--dir DIR] [--table events] [--durability sync|async] [--max-cached N]"
                );
                return;
            }
            other => panic!("unknown argument {other:?}"),
        }
    }

    std::fs::create_dir_all(&dir).expect("create --dir");
    let vfs: Arc<dyn rizzdb_log::Vfs> = Arc::new(StdVfs::new(&dir).expect("StdVfs::new"));
    let mut cfg = EngineConfig {
        row_storage: RowStorage::Lsm,
        maintenance: Maintenance::Background { workers: 2 },
        ..EngineConfig::default()
    };
    cfg.durable.segment_size = 4 * 1024 * 1024;
    let engine = match Engine::open(Arc::clone(&vfs), cfg.clone()) {
        Ok(e) => Arc::new(e),
        Err(rizzdb_core::Error::NotADatabase) => {
            Arc::new(Engine::create(vfs, cfg).expect("Engine::create"))
        }
        Err(e) => panic!("failed to open event database at {}: {e}", dir.display()),
    };

    let store = match max_cached {
        Some(n) => EventStore::open_lazy(Arc::clone(&engine), &table, n),
        None => EventStore::open(Arc::clone(&engine), &table),
    }
    .expect("EventStore::open")
    .with_durability(durability);

    let srv = EventHttpServer::bind(&addr, Arc::new(store)).expect("EventHttpServer::bind");
    println!("READY {}", srv.local_addr());

    // Keep serving until stdin closes (EOF) or process is terminated.
    let mut buf = String::new();
    let _ = std::io::Read::read_to_string(&mut std::io::stdin(), &mut buf);
    srv.shutdown();
}
