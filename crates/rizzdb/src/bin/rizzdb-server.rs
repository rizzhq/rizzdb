//! Standalone RizzDB PostgreSQL-wire server binary (`rizzdb-server`).
//!
//! Usage: `rizzdb-server [--data <dir>] [--listen 127.0.0.1:5432] [--storage row|column]`

use std::env;
use std::process;
use std::thread;
use std::time::Duration;

use rizzdb::server::{Server, ServerConfig};
use rizzdb::{Database, DatabaseConfig, StorageKind};

fn main() {
    let mut data_dir: Option<String> = None;
    let mut listen_addr = "127.0.0.1:5432".to_owned();
    let mut storage = StorageKind::Row;

    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--data" => {
                data_dir = args.next();
            }
            "--listen" => {
                if let Some(addr) = args.next() {
                    listen_addr = addr;
                }
            }
            "--storage" => match args.next().as_deref() {
                Some("row") => storage = StorageKind::Row,
                Some("column") => storage = StorageKind::Column,
                other => {
                    eprintln!("invalid --storage value: {other:?} (expected 'row' or 'column')");
                    process::exit(2);
                }
            },
            "--help" | "-h" => {
                println!(
                    "Usage: rizzdb-server [--data <dir>] [--listen 127.0.0.1:5432] [--storage row|column]"
                );
                return;
            }
            other => {
                eprintln!("unknown argument: {other}");
                process::exit(2);
            }
        }
    }

    let cfg = DatabaseConfig {
        storage,
        ..Default::default()
    };
    let db = match data_dir {
        Some(dir) => Database::open_or_create(&dir, cfg),
        None => Database::in_memory_with(cfg),
    };
    let db = match db {
        Ok(db) => db,
        Err(e) => {
            eprintln!("failed to open database: {e}");
            process::exit(1);
        }
    };

    let handle = match Server::start(db, ServerConfig { listen_addr }) {
        Ok(h) => h,
        Err(e) => {
            eprintln!("failed to start server: {e}");
            process::exit(1);
        }
    };

    println!("rizzdb-server listening on {}", handle.local_addr());
    loop {
        thread::sleep(Duration::from_secs(60));
    }
}
