//! Standalone RizzDB PostgreSQL-wire server binary (`rizzdb-server`).
//!
//! Usage:
//! - Server: `rizzdb-server [--data <dir>] [--listen 127.0.0.1:5432] [--storage row|column]
//!   [--user <name>] [--password-file <path> | --password <pw>] [--tls-cert <pem> --tls-key <pem>]
//!   [--require-tls] [--backup-root <dir>] [--allow-maintenance] [--metrics-listen <addr>]
//!   [--scrub-interval-secs <n>] [--scrub-bytes-per-sec <n>]
//!   [--connection-timeout-secs <n>] [--idle-in-txn-timeout-secs <n>]
//!   [--statement-timeout-secs <n>] [--max-connections <n>]
//!   [--memory-budget-mb <n>] [--soft-memory-limit-mb <n> | --soft-memory-limit-bytes <n>]
//!   [--workers <n>] [--write-set-spill-bytes <n>]`
//! - Verify: `rizzdb-server verify --data <dir> [--storage row|column] [--json]`
//!
//! Environment variable `RIZZDB_PASSWORD` is used when `--password-file` and `--password` are
//! omitted, avoiding plaintext passwords in process argument lists.

#![expect(
    clippy::exit,
    reason = "CLI server binary exits with explicit status codes"
)]

use std::env;
use std::path::PathBuf;
use std::process;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use rizzdb::{Database, DatabaseConfig, ScrubConfig, StorageKind, VerifyOptions, VerifyReport};
use rizzdb_server::{AuthConfig, AuthMethod, ResourceLimits, Server, ServerConfig, TlsConfig};

/// Abort-free process-wide allocator wrapper observing live heap bytes and per-query
/// `QueryAllocScope` telemetry (`ADR-0113`). Never arms a hard abort cap.
#[global_allocator]
static SERVER_ALLOC: rizzdb_core::CountingAlloc<std::alloc::System> =
    rizzdb_core::CountingAlloc::new();

fn parse_u64_flag(flag: &str, val: Option<String>) -> u64 {
    match val.as_deref().and_then(|s| s.parse::<u64>().ok()) {
        Some(n) if n > 0 => n,
        other => {
            eprintln!("invalid {flag} value: {other:?} (expected positive integer)");
            process::exit(2);
        }
    }
}

fn parse_timeout_secs(flag: &str, val: Option<&str>) -> Result<Option<Duration>, String> {
    match val.and_then(|s| s.parse::<u64>().ok()) {
        Some(0) => Ok(None),
        Some(n) => Ok(Some(Duration::from_secs(n))),
        None => Err(format!(
            "invalid {flag} value: {val:?} (expected non-negative integer; 0 disables)"
        )),
    }
}

fn parse_timeout_secs_flag(flag: &str, val: Option<String>) -> Option<Duration> {
    match parse_timeout_secs(flag, val.as_deref()) {
        Ok(d) => d,
        Err(msg) => {
            eprintln!("{msg}");
            process::exit(2);
        }
    }
}

/// Resolves the effective soft memory limit when `--soft-memory-limit-*` is omitted:
/// if `--memory-budget-mb` was explicitly set, derives a matching pressure watchdog ceiling
/// (`4/3 × memory_budget`, matching the 60%/80% auto-sizing ratio, clamped to detected container
/// memory when known) so the pressure controller stays active; otherwise uses the auto-sized
/// default.
fn resolve_soft_memory_limit(
    explicit_soft: Option<u64>,
    explicit_memory_budget: Option<u64>,
    effective_memory_bytes: Option<u64>,
    auto_soft: Option<u64>,
) -> Option<u64> {
    if explicit_soft.is_some() {
        return explicit_soft;
    }
    if let Some(budget) = explicit_memory_budget {
        let scaled = budget.saturating_mul(4) / 3;
        return Some(match effective_memory_bytes {
            Some(eff) if eff > 0 => scaled.min(eff).max(budget),
            _ => scaled.max(budget),
        });
    }
    auto_soft
}

/// Lower bound for `--write-set-spill-bytes` (1 KiB).
const MIN_WRITE_SET_SPILL_BYTES: usize = 1024;
/// Upper bound for `--write-set-spill-bytes` (1 GiB).
const MAX_WRITE_SET_SPILL_BYTES: usize = 1024 * 1024 * 1024;

fn parse_write_set_spill_bytes(val: Option<&str>) -> Result<usize, String> {
    let n = val.and_then(|s| s.parse::<usize>().ok()).ok_or_else(|| {
        format!("invalid --write-set-spill-bytes value: {val:?} (expected integer)")
    })?;
    if !(MIN_WRITE_SET_SPILL_BYTES..=MAX_WRITE_SET_SPILL_BYTES).contains(&n) {
        return Err(format!(
            "invalid --write-set-spill-bytes value: {n} (expected {MIN_WRITE_SET_SPILL_BYTES}..={MAX_WRITE_SET_SPILL_BYTES})"
        ));
    }
    Ok(n)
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

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

fn format_verify_json(report: &VerifyReport) -> String {
    let mut findings_json = String::from("[");
    for (idx, f) in report.findings.iter().enumerate() {
        if idx > 0 {
            findings_json.push(',');
        }
        use std::fmt::Write as _;
        let _ = write!(
            findings_json,
            "{{\"kind\":\"{}\",\"target\":\"{}\",\"detail\":\"{}\"}}",
            f.kind,
            json_escape(&f.target),
            json_escape(&f.detail),
        );
    }
    findings_json.push(']');
    let recovery_json = match &report.recovery {
        Some(rec) => format!(
            "{{\"replayed\":{},\"torn_tail\":{},\"discarded_tail_bytes\":{},\"lost_after_tear\":{},\"orphans_deleted\":{},\"derived_rebuilt\":{}}}",
            rec.replayed,
            rec.torn_tail,
            rec.discarded_tail_bytes,
            rec.lost_after_tear,
            rec.orphans_deleted.len(),
            rec.derived_rebuilt.len(),
        ),
        None => "null".to_owned(),
    };
    format!(
        "{{\"ok\":{},\"manifest_n\":{},\"files_checked\":{},\"wal_segments_checked\":{},\"tables_checked\":{},\"indexes_checked\":{},\"blobs_checked\":{},\"bytes_checked\":{},\"recovery\":{},\"findings\":{}}}",
        report.is_ok(),
        report.manifest_n,
        report.files_checked,
        report.wal_segments_checked,
        report.tables_checked,
        report.indexes_checked,
        report.blobs_checked,
        report.bytes_checked,
        recovery_json,
        findings_json,
    )
}

fn run_verify_subcommand(mut args: impl Iterator<Item = String>) {
    let mut data_dir: Option<String> = None;
    let mut storage = StorageKind::Row;
    let mut json = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--data" => data_dir = args.next(),
            "--storage" => match args.next().as_deref() {
                Some("row") => storage = StorageKind::Row,
                Some("column") => storage = StorageKind::Column,
                other => {
                    eprintln!("invalid --storage value: {other:?} (expected 'row' or 'column')");
                    process::exit(2);
                }
            },
            "--json" => json = true,
            "--help" | "-h" => {
                println!(
                    "Usage: rizzdb-server verify --data <dir> [--storage row|column] [--json]"
                );
                return;
            }
            other => {
                eprintln!("unknown verify argument: {other}");
                process::exit(2);
            }
        }
    }
    let Some(dir) = data_dir else {
        eprintln!("verify requires --data <dir>");
        process::exit(2);
    };
    let cfg = DatabaseConfig {
        storage,
        workers: 0,
        ..Default::default()
    };
    let report = match Database::verify_offline(&dir, cfg, VerifyOptions::default()) {
        Ok(r) => r,
        Err(e) => {
            if json {
                println!(
                    "{{\"ok\":false,\"error\":\"{}\",\"findings\":[]}}",
                    json_escape(&format!("verify failed: {e}"))
                );
            } else {
                eprintln!("verify failed at {dir:?}: {e}");
            }
            process::exit(1);
        }
    };
    if json {
        println!("{}", format_verify_json(&report));
    } else {
        let rec_summary = match &report.recovery {
            Some(rec) => format!(
                " replay_preview=(replayed={} torn_tail={} discarded_tail_bytes={} derived_rebuilt={})",
                rec.replayed,
                rec.torn_tail,
                rec.discarded_tail_bytes,
                rec.derived_rebuilt.len(),
            ),
            None => String::new(),
        };
        if report.is_ok() {
            println!(
                "VERIFY OK: manifest={} files={} wal_segments={} tables={} indexes={} blobs={} bytes={}{}",
                report.manifest_n,
                report.files_checked,
                report.wal_segments_checked,
                report.tables_checked,
                report.indexes_checked,
                report.blobs_checked,
                report.bytes_checked,
                rec_summary,
            );
        } else {
            eprintln!(
                "VERIFY FAILED ({} finding(s)): manifest={} files={} wal_segments={} tables={} indexes={} blobs={} bytes={}{}",
                report.findings.len(),
                report.manifest_n,
                report.files_checked,
                report.wal_segments_checked,
                report.tables_checked,
                report.indexes_checked,
                report.blobs_checked,
                report.bytes_checked,
                rec_summary,
            );
            for f in &report.findings {
                eprintln!("  - {f}");
            }
        }
    }
    if !report.is_ok() {
        process::exit(1);
    }
}

fn main() {
    let mut args = env::args().skip(1).peekable();
    if args.peek().map(String::as_str) == Some("verify") {
        let _ = args.next();
        run_verify_subcommand(args);
        return;
    }

    let mut data_dir: Option<String> = None;
    let mut storage = StorageKind::Row;
    let mut user: Option<String> = None;
    let mut password: Option<String> = None;
    let mut password_file: Option<String> = None;
    let mut readonly_user: Option<String> = None;
    let mut readonly_password: Option<String> = None;
    let mut readonly_password_file: Option<String> = None;
    let mut readonly_password_env: Option<String> = None;
    let mut auth_method = AuthMethod::ScramSha256;
    let mut tls_cert: Option<String> = None;
    let mut tls_key: Option<String> = None;
    let mut require_tls = false;
    let mut scrub = ScrubConfig::default();
    let mut memory_budget: Option<u64> = None;
    let mut explicit_query_limit = false;
    let mut explicit_workers: Option<usize> = None;
    let mut write_set_spill_bytes: Option<usize> = None;
    let mut server_cfg = ServerConfig::default();

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--data" => data_dir = args.next(),
            "--listen" => {
                if let Some(addr) = args.next() {
                    server_cfg.listen_addr = addr;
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
            "--user" => {
                let Some(u) = args.next().filter(|s| !s.is_empty()) else {
                    eprintln!("--user requires a non-empty username");
                    process::exit(2);
                };
                user = Some(u);
            }
            "--password" => {
                eprintln!(
                    "warning: passing --password on the command line exposes secrets in process listings; prefer --password-file or RIZZDB_PASSWORD"
                );
                let Some(pw) = args.next() else {
                    eprintln!("--password requires a value");
                    process::exit(2);
                };
                password = Some(pw);
            }
            "--password-file" => {
                let Some(path) = args.next() else {
                    eprintln!("--password-file requires a file path");
                    process::exit(2);
                };
                password_file = Some(path);
            }
            "--readonly-user" => {
                let Some(u) = args.next().filter(|s| !s.is_empty()) else {
                    eprintln!("--readonly-user requires a non-empty username");
                    process::exit(2);
                };
                readonly_user = Some(u);
            }
            "--readonly-password" => {
                eprintln!(
                    "warning: passing --readonly-password on the command line exposes secrets in process listings; prefer --readonly-password-file or RIZZDB_READONLY_PASSWORD"
                );
                let Some(pw) = args.next() else {
                    eprintln!("--readonly-password requires a value");
                    process::exit(2);
                };
                readonly_password = Some(pw);
            }
            "--readonly-password-file" => {
                let Some(path) = args.next() else {
                    eprintln!("--readonly-password-file requires a file path");
                    process::exit(2);
                };
                readonly_password_file = Some(path);
            }
            "--readonly-password-env" => {
                let Some(var_name) = args.next().filter(|s| !s.is_empty()) else {
                    eprintln!("--readonly-password-env requires an environment variable name");
                    process::exit(2);
                };
                readonly_password_env = Some(var_name);
            }
            "--auth-method" => match args.next().as_deref() {
                Some("scram" | "scram-sha-256") => auth_method = AuthMethod::ScramSha256,
                Some("cleartext") => auth_method = AuthMethod::Cleartext,
                other => {
                    eprintln!(
                        "invalid --auth-method value: {other:?} (expected 'scram' or 'cleartext')"
                    );
                    process::exit(2);
                }
            },
            "--tls-cert" => tls_cert = args.next(),
            "--tls-key" => tls_key = args.next(),
            "--require-tls" => require_tls = true,
            "--backup-root" => server_cfg.backup_root = args.next().map(PathBuf::from),
            "--allow-maintenance" => server_cfg.allow_maintenance = true,
            "--metrics-listen" => server_cfg.metrics_addr = args.next(),
            "--scrub-interval-secs" => {
                let n = parse_u64_flag("--scrub-interval-secs", args.next());
                scrub.enabled = true;
                scrub.interval = Duration::from_secs(n);
            }
            "--scrub-bytes-per-sec" => {
                let n = parse_u64_flag("--scrub-bytes-per-sec", args.next());
                scrub.enabled = true;
                scrub.bytes_per_sec = n;
            }
            "--connection-timeout-secs" => {
                server_cfg.connection_timeout =
                    parse_timeout_secs_flag("--connection-timeout-secs", args.next());
            }
            "--idle-in-txn-timeout-secs" => {
                server_cfg.idle_in_transaction_timeout =
                    parse_timeout_secs_flag("--idle-in-txn-timeout-secs", args.next());
            }
            "--statement-timeout-secs" => {
                server_cfg.statement_timeout =
                    parse_timeout_secs_flag("--statement-timeout-secs", args.next());
            }
            "--max-connections" => {
                let n = parse_u64_flag("--max-connections", args.next());
                server_cfg.max_connections = Some(usize::try_from(n).unwrap_or(usize::MAX));
            }
            "--max-pre-auth-connections" => {
                let n = parse_u64_flag("--max-pre-auth-connections", args.next());
                server_cfg.max_pre_auth_connections =
                    Some(usize::try_from(n).unwrap_or(usize::MAX));
            }
            "--memory-budget-mb" => {
                let n = parse_u64_flag("--memory-budget-mb", args.next());
                memory_budget = Some(n.saturating_mul(1024 * 1024));
            }
            "--soft-memory-limit-mb" => {
                let n = parse_u64_flag("--soft-memory-limit-mb", args.next());
                server_cfg.soft_memory_limit_bytes = Some(n.saturating_mul(1024 * 1024));
            }
            "--soft-memory-limit-bytes" => {
                let n = parse_u64_flag("--soft-memory-limit-bytes", args.next());
                server_cfg.soft_memory_limit_bytes = Some(n);
            }
            "--query-memory-limit-mb" => {
                let n = parse_u64_flag("--query-memory-limit-mb", args.next());
                let bytes = usize::try_from(n)
                    .ok()
                    .and_then(|mb| mb.checked_mul(1024 * 1024))
                    .unwrap_or(usize::MAX);
                server_cfg.query_memory_limit = Some(bytes);
                explicit_query_limit = true;
            }
            "--workers" => {
                let raw = args.next();
                match raw.as_deref().and_then(|s| s.parse::<usize>().ok()) {
                    Some(n) if n <= 64 => explicit_workers = Some(n),
                    _ => {
                        eprintln!("invalid --workers value: {raw:?} (expected integer in 0..=64)");
                        process::exit(2);
                    }
                }
            }
            "--write-set-spill-bytes" => {
                let raw = args.next();
                match parse_write_set_spill_bytes(raw.as_deref()) {
                    Ok(bytes) => write_set_spill_bytes = Some(bytes),
                    Err(msg) => {
                        eprintln!("{msg}");
                        process::exit(2);
                    }
                }
            }
            "--shutdown-drain-secs" => {
                let raw = args.next();
                match raw.as_deref().and_then(|s| s.parse::<u64>().ok()) {
                    Some(n) => server_cfg.shutdown_drain_timeout = Duration::from_secs(n),
                    None => {
                        eprintln!(
                            "invalid --shutdown-drain-secs value: {raw:?} (expected non-negative integer)"
                        );
                        process::exit(2);
                    }
                }
            }
            "--help" | "-h" => {
                println!(
                    "Usage:\n  \
                     rizzdb-server [--data <dir>] [--listen 127.0.0.1:5432] \
                     [--storage row|column] [--user <name>] [--password-file <path> | --password <pw>] \
                     [--readonly-user <name> (--readonly-password-file <path> | --readonly-password-env <VAR> | --readonly-password <pw>)] \
                     [--auth-method scram|cleartext] [--tls-cert <pem> --tls-key <pem>] [--require-tls] \
                     [--backup-root <dir>] [--allow-maintenance] [--metrics-listen <addr>] \
                     [--scrub-interval-secs <n>] [--scrub-bytes-per-sec <n>] \
                     [--connection-timeout-secs <n>] [--idle-in-txn-timeout-secs <n>] \
                     [--statement-timeout-secs <n>] [--max-connections <n>] \
                     [--max-pre-auth-connections <n>] [--memory-budget-mb <n>] \
                     [--soft-memory-limit-mb <n> | --soft-memory-limit-bytes <n>] \
                     [--query-memory-limit-mb <n>] [--workers <n>] [--write-set-spill-bytes <n>] \
                     [--shutdown-drain-secs <n>]\n  \
                     rizzdb-server verify --data <dir> [--storage row|column] [--json]\n  \
                     Environment: RIZZDB_PASSWORD, RIZZDB_READONLY_PASSWORD"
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
        let pw = read_password_file(&path);
        if pw.is_empty() {
            eprintln!(
                "error: --password-file {path:?} is empty; refusing to start with an empty password"
            );
            process::exit(2);
        }
        Some(pw)
    } else if let Some(pw) = password {
        if pw.is_empty() {
            eprintln!("error: --password must not be empty");
            process::exit(2);
        }
        Some(pw)
    } else {
        match env::var("RIZZDB_PASSWORD") {
            Ok(pw) if pw.is_empty() => {
                eprintln!(
                    "error: RIZZDB_PASSWORD is set to an empty string; unset it to run without authentication or provide a non-empty password"
                );
                process::exit(2);
            }
            Ok(pw) => Some(pw),
            Err(env::VarError::NotPresent) => None,
            Err(env::VarError::NotUnicode(_)) => {
                eprintln!("error: RIZZDB_PASSWORD is not valid UTF-8");
                process::exit(2);
            }
        }
    };

    if user.is_some() && resolved_password.is_none() {
        eprintln!("--user requires --password, --password-file, or RIZZDB_PASSWORD");
        process::exit(2);
    }

    let resolved_readonly_password = if let Some(path) = readonly_password_file {
        let pw = read_password_file(&path);
        if pw.is_empty() {
            eprintln!(
                "error: --readonly-password-file {path:?} is empty; refusing to start with an empty password"
            );
            process::exit(2);
        }
        Some(pw)
    } else if let Some(var_name) = readonly_password_env {
        match env::var(&var_name) {
            Ok(pw) if pw.is_empty() => {
                eprintln!("error: environment variable {var_name:?} is empty");
                process::exit(2);
            }
            Ok(pw) => Some(pw),
            Err(env::VarError::NotPresent) => {
                eprintln!(
                    "error: environment variable {var_name:?} specified by --readonly-password-env is not set"
                );
                process::exit(2);
            }
            Err(env::VarError::NotUnicode(_)) => {
                eprintln!("error: environment variable {var_name:?} is not valid UTF-8");
                process::exit(2);
            }
        }
    } else if let Some(pw) = readonly_password {
        if pw.is_empty() {
            eprintln!("error: --readonly-password must not be empty");
            process::exit(2);
        }
        Some(pw)
    } else {
        match env::var("RIZZDB_READONLY_PASSWORD") {
            Ok(pw) if pw.is_empty() => {
                eprintln!("error: RIZZDB_READONLY_PASSWORD is set to an empty string");
                process::exit(2);
            }
            Ok(pw) => Some(pw),
            Err(env::VarError::NotPresent) => None,
            Err(env::VarError::NotUnicode(_)) => {
                eprintln!("error: RIZZDB_READONLY_PASSWORD is not valid UTF-8");
                process::exit(2);
            }
        }
    };

    if readonly_user.is_some() && resolved_readonly_password.is_none() {
        eprintln!(
            "--readonly-user requires --readonly-password-file, --readonly-password-env, --readonly-password, or RIZZDB_READONLY_PASSWORD"
        );
        process::exit(2);
    }
    if readonly_user.is_none() && resolved_readonly_password.is_some() {
        eprintln!("error: read-only password configured without --readonly-user <name>");
        process::exit(2);
    }
    if let Some(ro_u) = &readonly_user {
        let Some(rw_u) = user.as_deref().filter(|s| !s.is_empty()) else {
            eprintln!("--readonly-user requires an explicit --user <name> and primary password");
            process::exit(2);
        };
        if rw_u == ro_u {
            eprintln!("error: --readonly-user {ro_u:?} must differ from --user");
            process::exit(2);
        }
    }

    if resolved_password.is_some() && auth_method == AuthMethod::Cleartext && !require_tls {
        eprintln!(
            "WARNING: --auth-method cleartext enabled without --require-tls; passwords will be sent in plaintext"
        );
    }

    server_cfg.auth = resolved_password.map(|pw| AuthConfig {
        user,
        password: pw,
        method: auth_method,
    });
    server_cfg.readonly_auth = readonly_user
        .zip(resolved_readonly_password)
        .map(|(ro_u, pw)| AuthConfig {
            user: Some(ro_u),
            password: pw,
            method: auth_method,
        });
    server_cfg.tls = match (tls_cert, tls_key) {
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

    let limits = ResourceLimits::detect();
    let auto = limits.auto_sized_defaults();
    let explicit_memory_budget = memory_budget;
    if memory_budget.is_none() {
        memory_budget = auto.memory_budget_bytes;
    }
    server_cfg.soft_memory_limit_bytes = resolve_soft_memory_limit(
        server_cfg.soft_memory_limit_bytes,
        explicit_memory_budget,
        limits.effective_memory_bytes,
        auto.soft_memory_limit_bytes,
    );
    let workers = explicit_workers.unwrap_or(auto.workers);
    if memory_budget.is_some() && !explicit_query_limit {
        server_cfg.query_memory_limit = None;
    }
    server_cfg.process_allocated_bytes = Some(Arc::new(|| SERVER_ALLOC.live() as u64));
    server_cfg.data_dir = data_dir.as_ref().map(PathBuf::from);
    server_cfg.resource_limits = Some(limits.clone());
    eprintln!(
        "rizzdb-server event=resource_limits memory_source={} effective_memory_bytes={} memory_budget_bytes={} soft_memory_limit_bytes={} effective_cpus={:.2} workers={}",
        limits.memory_source.as_str(),
        limits.effective_memory_bytes.unwrap_or(0),
        memory_budget.unwrap_or(0),
        server_cfg.soft_memory_limit_bytes.unwrap_or(0),
        limits.effective_cpus,
        workers,
    );
    let cfg = DatabaseConfig {
        storage,
        workers,
        memory_budget,
        query_memory_limit: server_cfg.query_memory_limit,
        scrub,
        write_set_spill_bytes,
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

    let handle = match Server::start(db, server_cfg) {
        Ok(h) => h,
        Err(e) => {
            eprintln!("failed to start server: {e}");
            process::exit(1);
        }
    };

    #[cfg(unix)]
    let (sig_rx, sigint_flag) = {
        use std::os::unix::net::UnixStream;
        use std::sync::Arc;
        use std::sync::atomic::AtomicBool;

        use signal_hook::consts::signal::{SIGINT, SIGTERM};

        let (rx, tx_term) = match UnixStream::pair() {
            Ok(p) => p,
            Err(e) => {
                eprintln!("failed to create shutdown signal pipe: {e}");
                let _ = handle.shutdown_fast();
                process::exit(1);
            }
        };
        let tx_int = match tx_term.try_clone() {
            Ok(tx) => tx,
            Err(e) => {
                eprintln!("failed to clone shutdown signal pipe: {e}");
                let _ = handle.shutdown_fast();
                process::exit(1);
            }
        };
        let int_flag = Arc::new(AtomicBool::new(false));
        if let Err(e) = signal_hook::flag::register(SIGINT, Arc::clone(&int_flag)) {
            eprintln!("failed to register SIGINT flag: {e}");
            let _ = handle.shutdown_fast();
            process::exit(1);
        }
        if let Err(e) = signal_hook::low_level::pipe::register(SIGTERM, tx_term) {
            eprintln!("failed to register SIGTERM handler: {e}");
            let _ = handle.shutdown_fast();
            process::exit(1);
        }
        if let Err(e) = signal_hook::low_level::pipe::register(SIGINT, tx_int) {
            eprintln!("failed to register SIGINT handler: {e}");
            let _ = handle.shutdown_fast();
            process::exit(1);
        }
        (rx, int_flag)
    };

    println!("rizzdb-server listening on {}", handle.local_addr());
    if let Some(maddr) = handle.metrics_addr() {
        println!("rizzdb-server metrics on http://{maddr}/metrics");
    }
    #[cfg(unix)]
    wait_for_shutdown_signal(handle, sig_rx, sigint_flag);
    #[cfg(not(unix))]
    wait_for_shutdown_signal(handle);
}

#[cfg(unix)]
#[allow(clippy::disallowed_methods)] // OS signal escalation thread at binary entry point (ADR-0011, ADR-0110)
fn wait_for_shutdown_signal(
    handle: rizzdb_server::ServerHandle,
    mut sig_rx: std::os::unix::net::UnixStream,
    sigint_flag: std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    use std::io::Read;
    use std::sync::atomic::Ordering;

    // Block on standard `libc::read` (not raw `rustix::event::poll`) so TSan's deferred-signal
    // interceptor delivers SIGTERM/SIGINT promptly while waiting.
    let mut b = [0u8; 1];
    loop {
        match sig_rx.read(&mut b) {
            Ok(_) => break,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    let got_sigint = sigint_flag.load(Ordering::Acquire);

    let res = if got_sigint {
        eprintln!("rizzdb-server event=shutdown_signal signal=SIGINT phase=fast");
        handle.shutdown_fast()
    } else {
        eprintln!("rizzdb-server event=shutdown_signal signal=SIGTERM phase=drain");
        if let Some(ctrl) = handle.shutdown_controller() {
            // Watch for a second SIGTERM or SIGINT during drain to escalate immediately.
            let _ = thread::Builder::new()
                .name("rizzdb-sig-escalate".to_owned())
                .spawn(move || {
                    let mut b2 = [0u8; 1];
                    loop {
                        match sig_rx.read(&mut b2) {
                            Ok(n) if n > 0 => {
                                eprintln!("rizzdb-server event=shutdown_escalate phase=fast");
                                ctrl.escalate_fast_shutdown();
                                break;
                            }
                            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                            _ => break,
                        }
                    }
                });
        }
        handle.shutdown()
    };

    if let Err(e) = res {
        eprintln!("rizzdb-server event=shutdown_error error={e}");
        process::exit(1);
    }
    eprintln!("rizzdb-server event=shutdown_complete");
}

#[cfg(not(unix))]
fn wait_for_shutdown_signal(_handle: rizzdb_server::ServerHandle) {
    loop {
        thread::sleep(Duration::from_secs(60));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_set_spill_bytes_bounds() {
        assert_eq!(parse_write_set_spill_bytes(Some("1024")), Ok(1024));
        assert_eq!(parse_write_set_spill_bytes(Some("8192")), Ok(8192));
        assert_eq!(
            parse_write_set_spill_bytes(Some(&MAX_WRITE_SET_SPILL_BYTES.to_string())),
            Ok(MAX_WRITE_SET_SPILL_BYTES)
        );
        assert!(parse_write_set_spill_bytes(None).is_err());
        assert!(parse_write_set_spill_bytes(Some("0")).is_err());
        assert!(parse_write_set_spill_bytes(Some("1023")).is_err());
        assert!(
            parse_write_set_spill_bytes(Some(&(MAX_WRITE_SET_SPILL_BYTES + 1).to_string()))
                .is_err()
        );
        assert!(parse_write_set_spill_bytes(Some("abc")).is_err());
    }

    #[test]
    fn timeout_secs_flag_accepts_zero_as_disabled_and_rejects_invalid() {
        assert_eq!(
            parse_timeout_secs("--statement-timeout-secs", Some("0")),
            Ok(None)
        );
        assert_eq!(
            parse_timeout_secs("--connection-timeout-secs", Some("0")),
            Ok(None)
        );
        assert_eq!(
            parse_timeout_secs("--idle-in-txn-timeout-secs", Some("0")),
            Ok(None)
        );
        assert_eq!(
            parse_timeout_secs("--statement-timeout-secs", Some("45")),
            Ok(Some(Duration::from_secs(45)))
        );
        assert!(parse_timeout_secs("--statement-timeout-secs", None).is_err());
        assert!(parse_timeout_secs("--statement-timeout-secs", Some("-1")).is_err());
        assert!(parse_timeout_secs("--statement-timeout-secs", Some("abc")).is_err());
    }

    #[test]
    fn resolve_soft_memory_limit_auto_enables_watchdog_for_explicit_budget() {
        let mb = 1024 * 1024;
        // Explicit --memory-budget-mb without --soft-memory-limit-* auto-derives 4/3 * budget.
        assert_eq!(
            resolve_soft_memory_limit(None, Some(120 * mb), Some(1024 * mb), Some(800 * mb)),
            Some(160 * mb)
        );
        // Clamped to container effective memory when 4/3 * budget exceeds it, but never below budget.
        assert_eq!(
            resolve_soft_memory_limit(None, Some(220 * mb), Some(256 * mb), Some(204 * mb)),
            Some(256 * mb)
        );
        // Explicit --soft-memory-limit-* always wins.
        assert_eq!(
            resolve_soft_memory_limit(
                Some(90 * mb),
                Some(120 * mb),
                Some(1024 * mb),
                Some(800 * mb)
            ),
            Some(90 * mb)
        );
        // Neither explicit -> falls back to auto_soft.
        assert_eq!(
            resolve_soft_memory_limit(None, None, Some(1024 * mb), Some(800 * mb)),
            Some(800 * mb)
        );
    }
}
