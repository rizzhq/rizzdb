//! Standalone RizzDB PostgreSQL-wire server binary (`rizzdb-server`).
//!
//! Usage: `rizzdb-server [--data <dir>] [--listen 127.0.0.1:5432] [--storage row|column]
//! [--user <name>] [--password <pw>] [--tls-cert <pem> --tls-key <pem>] [--require-tls]
//! [--metrics-listen <addr>] [--connection-timeout-secs <n>] [--idle-in-txn-timeout-secs <n>]
//! [--max-connections <n>]`

use std::env;
use std::process;
use std::thread;
use std::time::Duration;

use rizzdb::server::{AuthConfig, Server, ServerConfig, TlsConfig};
use rizzdb::{Database, DatabaseConfig, StorageKind};

fn parse_u64_flag(flag: &str, val: Option<String>) -> u64 {
    match val.as_deref().and_then(|s| s.parse::<u64>().ok()) {
        Some(n) if n > 0 => n,
        other => {
            eprintln!("invalid {flag} value: {other:?} (expected positive integer)");
            process::exit(2);
        }
    }
}

fn main() {
    let mut data_dir: Option<String> = None;
    let mut listen_addr = "127.0.0.1:5432".to_owned();
    let mut storage = StorageKind::Row;
    let mut user: Option<String> = None;
    let mut password: Option<String> = None;
    let mut tls_cert: Option<String> = None;
    let mut tls_key: Option<String> = None;
    let mut require_tls = false;
    let mut metrics_addr: Option<String> = None;
    let mut connection_timeout: Option<Duration> = None;
    let mut idle_in_transaction_timeout: Option<Duration> = None;
    let mut max_connections: Option<usize> = None;

    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--data" => data_dir = args.next(),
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
            "--user" => user = args.next(),
            "--password" => password = args.next(),
            "--tls-cert" => tls_cert = args.next(),
            "--tls-key" => tls_key = args.next(),
            "--require-tls" => require_tls = true,
            "--metrics-listen" => metrics_addr = args.next(),
            "--connection-timeout-secs" => {
                let n = parse_u64_flag("--connection-timeout-secs", args.next());
                connection_timeout = Some(Duration::from_secs(n));
            }
            "--idle-in-txn-timeout-secs" => {
                let n = parse_u64_flag("--idle-in-txn-timeout-secs", args.next());
                idle_in_transaction_timeout = Some(Duration::from_secs(n));
            }
            "--max-connections" => {
                let n = parse_u64_flag("--max-connections", args.next());
                max_connections = Some(usize::try_from(n).unwrap_or(usize::MAX));
            }
            "--help" | "-h" => {
                println!(
                    "Usage: rizzdb-server [--data <dir>] [--listen 127.0.0.1:5432] \
                     [--storage row|column] [--user <name>] [--password <pw>] \
                     [--tls-cert <pem> --tls-key <pem>] [--require-tls] \
                     [--metrics-listen <addr>] [--connection-timeout-secs <n>] \
                     [--idle-in-txn-timeout-secs <n>] [--max-connections <n>]"
                );
                return;
            }
            other => {
                eprintln!("unknown argument: {other}");
                process::exit(2);
            }
        }
    }

    let auth = password.map(|pw| AuthConfig { user, password: pw });
    let tls = match (tls_cert, tls_key) {
        (Some(cert), Some(key)) => match TlsConfig::from_pem_files(&cert, &key, require_tls) {
            Ok(t) => Some(t),
            Err(e) => {
                eprintln!("failed to load TLS credentials: {e}");
                process::exit(1);
            }
        },
        (None, None) => {
            if require_tls {
                eprintln!("--require-tls requires both --tls-cert and --tls-key");
                process::exit(2);
            }
            None
        }
        _ => {
            eprintln!("both --tls-cert and --tls-key must be specified together");
            process::exit(2);
        }
    };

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

    let server_cfg = ServerConfig {
        listen_addr,
        auth,
        tls,
        connection_timeout,
        idle_in_transaction_timeout,
        metrics_addr,
        max_connections,
        ..Default::default()
    };
    let handle = match Server::start(db, server_cfg) {
        Ok(h) => h,
        Err(e) => {
            eprintln!("failed to start server: {e}");
            process::exit(1);
        }
    };

    println!("rizzdb-server listening on {}", handle.local_addr());
    if let Some(maddr) = handle.metrics_addr() {
        println!("rizzdb-server metrics on http://{maddr}/metrics");
    }
    loop {
        thread::sleep(Duration::from_secs(60));
    }
}
