//! Standalone RizzDB PostgreSQL-wire server binary (`rizzdb-server`).
//!
//! Usage: `rizzdb-server [--data <dir>] [--listen 127.0.0.1:5432] [--storage row|column]
//! [--user <name>] [--password-file <path> | --password <pw>] [--tls-cert <pem> --tls-key <pem>]
//! [--require-tls] [--backup-root <dir>] [--allow-maintenance] [--metrics-listen <addr>]
//! [--connection-timeout-secs <n>] [--idle-in-txn-timeout-secs <n>]
//! [--statement-timeout-secs <n>] [--max-connections <n>]`
//!
//! Environment variable `RIZZDB_PASSWORD` is used when `--password-file` and `--password` are
//! omitted, avoiding plaintext passwords in process argument lists.

use std::env;
use std::path::PathBuf;
use std::process;
use std::thread;
use std::time::Duration;

use rizzdb::{Database, DatabaseConfig, StorageKind};
use rizzdb_server::{AuthConfig, Server, ServerConfig, TlsConfig};

fn parse_u64_flag(flag: &str, val: Option<String>) -> u64 {
    match val.as_deref().and_then(|s| s.parse::<u64>().ok()) {
        Some(n) if n > 0 => n,
        other => {
            eprintln!("invalid {flag} value: {other:?} (expected positive integer)");
            process::exit(2);
        }
    }
}

#[allow(clippy::disallowed_methods)] // CLI reads secret file once at process startup (ADR-0011)
fn read_password_file(path: &str) -> String {
    match std::fs::read_to_string(path) {
        Ok(s) => s
            .strip_suffix("\r\n")
            .or_else(|| s.strip_suffix('\n'))
            .unwrap_or(&s)
            .to_owned(),
        Err(e) => {
            eprintln!("failed to read --password-file {path:?}: {e}");
            process::exit(1);
        }
    }
}

fn main() {
    let mut data_dir: Option<String> = None;
    let mut listen_addr = "127.0.0.1:5432".to_owned();
    let mut storage = StorageKind::Row;
    let mut user: Option<String> = None;
    let mut password: Option<String> = None;
    let mut password_file: Option<String> = None;
    let mut tls_cert: Option<String> = None;
    let mut tls_key: Option<String> = None;
    let mut require_tls = false;
    let mut backup_root: Option<PathBuf> = None;
    let mut allow_maintenance = false;
    let mut metrics_addr: Option<String> = None;
    let mut connection_timeout: Option<Duration> = None;
    let mut idle_in_transaction_timeout: Option<Duration> = None;
    let mut statement_timeout: Option<Duration> = None;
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
            "--password" => {
                eprintln!(
                    "warning: passing --password on the command line exposes secrets in process listings; prefer --password-file or RIZZDB_PASSWORD"
                );
                password = args.next();
            }
            "--password-file" => password_file = args.next(),
            "--tls-cert" => tls_cert = args.next(),
            "--tls-key" => tls_key = args.next(),
            "--require-tls" => require_tls = true,
            "--backup-root" => backup_root = args.next().map(PathBuf::from),
            "--allow-maintenance" => allow_maintenance = true,
            "--metrics-listen" => metrics_addr = args.next(),
            "--connection-timeout-secs" => {
                let n = parse_u64_flag("--connection-timeout-secs", args.next());
                connection_timeout = Some(Duration::from_secs(n));
            }
            "--idle-in-txn-timeout-secs" => {
                let n = parse_u64_flag("--idle-in-txn-timeout-secs", args.next());
                idle_in_transaction_timeout = Some(Duration::from_secs(n));
            }
            "--statement-timeout-secs" => {
                let n = parse_u64_flag("--statement-timeout-secs", args.next());
                statement_timeout = Some(Duration::from_secs(n));
            }
            "--max-connections" => {
                let n = parse_u64_flag("--max-connections", args.next());
                max_connections = Some(usize::try_from(n).unwrap_or(usize::MAX));
            }
            "--help" | "-h" => {
                println!(
                    "Usage: rizzdb-server [--data <dir>] [--listen 127.0.0.1:5432] \
                     [--storage row|column] [--user <name>] [--password-file <path> | --password <pw>] \
                     [--tls-cert <pem> --tls-key <pem>] [--require-tls] [--backup-root <dir>] \
                     [--allow-maintenance] [--metrics-listen <addr>] [--connection-timeout-secs <n>] \
                     [--idle-in-txn-timeout-secs <n>] [--statement-timeout-secs <n>] \
                     [--max-connections <n>]\n\
                     Environment: RIZZDB_PASSWORD (used if --password-file/--password omitted)"
                );
                return;
            }
            other => {
                eprintln!("unknown argument: {other}");
                process::exit(2);
            }
        }
    }

    let resolved_password = if let Some(path) = password_file {
        Some(read_password_file(&path))
    } else if password.is_some() {
        password
    } else {
        env::var("RIZZDB_PASSWORD").ok().filter(|s| !s.is_empty())
    };

    let auth = resolved_password.map(|pw| AuthConfig { user, password: pw });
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
        statement_timeout,
        backup_root,
        allow_maintenance,
        metrics_addr,
        max_connections,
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
