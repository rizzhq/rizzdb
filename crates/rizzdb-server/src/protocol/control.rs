//! Control-command parsing and execution (`BEGIN`/`COMMIT`/`ROLLBACK`/`SAVEPOINT`/`SET`/`SHOW`/`BACKUP`/`VERIFY`) (`ADR-0110`).

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use rizzdb_core::{DataType, Error, Result, Value};
use rizzdb_log::{StdVfs, Vfs};
use rizzdb_query::{
    BeginOutcome, CommitOutcome, GucAction, ResultSet, SessionGucs, peek_leading_sql_keyword,
    strip_leading_sql_comments, strip_sql_comments,
};
use rizzdb_txn::{BackupOptions, VerifyOptions};

use super::session::{ControlCommand, DiscardKind, PortalResult, SessionState};
use super::simple::{check_not_aborted, resolve_result_formats};
use crate::ServerRuntime;

const MAX_CONTROL_CMD_BYTES: usize = 16 * 1024;
/// Maximum byte length of a `COPY ...` control command header accepted by [`parse_control_command`].
const MAX_COPY_CONTROL_CMD_BYTES: usize = 256 * 1024;

/// Parses `DEALLOCATE [PREPARE] { name | ALL }`, preserving double-quoted identifiers containing
/// spaces or escaped quotes (`"my stmt"`, `"a""b"`).
fn parse_deallocate_command(clean: &str) -> Result<ControlCommand> {
    let after_kw = clean.get("DEALLOCATE".len()..).unwrap_or("").trim_start();
    if after_kw.is_empty() {
        return Err(Error::InvalidQuery {
            message: "syntax error at end of DEALLOCATE".to_owned(),
        });
    }
    let target = if after_kw.len() >= "PREPARE".len()
        && after_kw.as_bytes()[.."PREPARE".len()].eq_ignore_ascii_case(b"PREPARE")
        && after_kw
            .as_bytes()
            .get("PREPARE".len())
            .is_some_and(|b| b.is_ascii_whitespace() || *b == b'"')
    {
        after_kw["PREPARE".len()..].trim()
    } else {
        after_kw.trim()
    };
    if target.is_empty() {
        return Err(Error::InvalidQuery {
            message: "syntax error at end of DEALLOCATE".to_owned(),
        });
    }
    if target.eq_ignore_ascii_case("ALL") {
        return Ok(ControlCommand::Deallocate(None));
    }
    if target.starts_with('"') {
        let bytes = target.as_bytes();
        let mut i = 1;
        let mut out = String::new();
        let mut closed = false;
        while i < bytes.len() {
            if bytes[i] == b'"' {
                if bytes.get(i + 1) == Some(&b'"') {
                    out.push('"');
                    i += 2;
                } else {
                    closed = true;
                    i += 1;
                    break;
                }
            } else {
                let ch = target[i..].chars().next().expect("valid utf8");
                out.push(ch);
                i += ch.len_utf8();
            }
        }
        if !closed || !target[i..].trim().is_empty() {
            return Err(Error::InvalidQuery {
                message: format!("invalid DEALLOCATE statement name {target:?}"),
            });
        }
        return Ok(ControlCommand::Deallocate(Some(out)));
    }
    if target.split_whitespace().count() != 1 {
        return Err(Error::InvalidQuery {
            message: format!("invalid DEALLOCATE statement name {target:?}"),
        });
    }
    Ok(ControlCommand::Deallocate(Some(target.to_owned())))
}

pub(super) fn parse_control_command(stmt: &str) -> Result<Option<ControlCommand>> {
    let trimmed = strip_leading_sql_comments(stmt)
        .trim()
        .trim_end_matches(';')
        .trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    // Peek only the leading ASCII keyword (supporting glued comments like `BEGIN/*c*/`) before
    // allocating so multi-megabyte DML/SELECT statements never trigger full-string copies.
    let first_raw = peek_leading_sql_keyword(trimmed);
    let is_copy = first_raw.eq_ignore_ascii_case("COPY");
    let is_control = is_copy
        || first_raw.eq_ignore_ascii_case("BEGIN")
        || first_raw.eq_ignore_ascii_case("START")
        || first_raw.eq_ignore_ascii_case("COMMIT")
        || first_raw.eq_ignore_ascii_case("END")
        || first_raw.eq_ignore_ascii_case("ROLLBACK")
        || first_raw.eq_ignore_ascii_case("ABORT")
        || first_raw.eq_ignore_ascii_case("SAVEPOINT")
        || first_raw.eq_ignore_ascii_case("RELEASE")
        || first_raw.eq_ignore_ascii_case("LISTEN")
        || first_raw.eq_ignore_ascii_case("UNLISTEN")
        || first_raw.eq_ignore_ascii_case("NOTIFY")
        || first_raw.eq_ignore_ascii_case("SET")
        || first_raw.eq_ignore_ascii_case("RESET")
        || first_raw.eq_ignore_ascii_case("SHOW")
        || first_raw.eq_ignore_ascii_case("DEALLOCATE")
        || first_raw.eq_ignore_ascii_case("DISCARD")
        || first_raw.eq_ignore_ascii_case("CLOSE")
        || first_raw.eq_ignore_ascii_case("BACKUP")
        || first_raw.eq_ignore_ascii_case("VERIFY");
    if !is_control {
        return Ok(None);
    }
    let max_len = if is_copy {
        MAX_COPY_CONTROL_CMD_BYTES
    } else {
        MAX_CONTROL_CMD_BYTES
    };
    if trimmed.len() > max_len {
        return Err(Error::InvalidQuery {
            message: format!("control command exceeds maximum length ({max_len} bytes)"),
        });
    }
    let clean_owned = strip_sql_comments(trimmed)?;
    let clean = clean_owned.trim().trim_end_matches(';').trim();
    let upper = clean.to_ascii_uppercase();
    let words: Vec<&str> = upper.split_whitespace().collect();
    let first = peek_leading_sql_keyword(&upper);
    match first {
        "BEGIN" | "START" => parse_begin_command(&words).map(Some),
        "COMMIT" | "END" => parse_commit_command(&words).map(Some),
        "ROLLBACK" | "ABORT" => parse_rollback_command(&words, clean).map(Some),
        "SAVEPOINT" => parse_savepoint_command(clean).map(Some),
        "RELEASE" => parse_release_command(clean).map(Some),
        "LISTEN" | "UNLISTEN" | "NOTIFY" => Err(Error::Unsupported {
            message: "LISTEN/UNLISTEN/NOTIFY is not supported in RizzDB".to_owned(),
        }),
        "SET" => parse_set_command(&words, clean).map(Some),
        "RESET" => parse_reset_command(&words, clean).map(Some),
        "SHOW" => parse_show_command(&words, clean).map(Some),
        "DEALLOCATE" => parse_deallocate_command(clean).map(Some),
        "DISCARD" => parse_discard_command(&words).map(Some),
        "CLOSE" => parse_close_command(&words, clean).map(Some),
        "COPY" => crate::copy::parse_copy_command(clean)
            .map(ControlCommand::Copy)
            .map(Some),
        "BACKUP" => {
            let dest = parse_backup_dest(clean)?;
            Ok(Some(ControlCommand::Backup(dest)))
        }
        "VERIFY" => match words.as_slice() {
            ["VERIFY"] | ["VERIFY", "DATABASE"] => Ok(Some(ControlCommand::Verify)),
            _ => Err(Error::InvalidQuery {
                message: "syntax: VERIFY [DATABASE]".to_owned(),
            }),
        },
        _ => Ok(None),
    }
}

fn parse_begin_command(words: &[&str]) -> Result<ControlCommand> {
    let mut idx = 1;
    if words[0] == "START" {
        if words.get(idx).copied() != Some("TRANSACTION") {
            return Err(Error::Unsupported {
                message: "expected START TRANSACTION".to_owned(),
            });
        }
        idx += 1;
    } else if matches!(words.get(idx).copied(), Some("WORK" | "TRANSACTION")) {
        idx += 1;
    }
    while idx < words.len() {
        let tok = words[idx].trim_end_matches(',');
        if tok.is_empty() {
            idx += 1;
            continue;
        }
        if tok == "READ" {
            let next = words
                .get(idx + 1)
                .copied()
                .unwrap_or("")
                .trim_end_matches(',');
            if next == "WRITE" {
                idx += 2;
                continue;
            }
            return Err(Error::Unsupported {
                message: "READ ONLY transactions are not supported (RizzDB executes Snapshot Isolation read-write transactions)".to_owned(),
            });
        }
        if tok == "ISOLATION" {
            let level = words.get(idx + 1).copied().unwrap_or("");
            let a = words
                .get(idx + 2)
                .copied()
                .unwrap_or("")
                .trim_end_matches(',');
            let b = words
                .get(idx + 3)
                .copied()
                .unwrap_or("")
                .trim_end_matches(',');
            if level == "LEVEL" && a == "REPEATABLE" && b == "READ" {
                idx += 4;
                continue;
            }
            return Err(Error::Unsupported {
                message: "unsupported transaction isolation level (only REPEATABLE READ / Snapshot Isolation is supported)".to_owned(),
            });
        }
        return Err(Error::Unsupported {
            message: format!("unsupported BEGIN/START TRANSACTION option {tok:?}"),
        });
    }
    Ok(ControlCommand::Begin)
}

fn parse_commit_command(words: &[&str]) -> Result<ControlCommand> {
    match words.get(1..) {
        Some([]) | Some(["WORK"]) | Some(["TRANSACTION"]) => Ok(ControlCommand::Commit),
        _ => Err(Error::Unsupported {
            message: format!("unsupported COMMIT/END clause: {}", words.join(" ")),
        }),
    }
}

fn parse_savepoint_ident(raw: &str, ctx: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(Error::InvalidQuery {
            message: format!("expected savepoint name in {ctx}"),
        });
    }
    if let Some(rest) = trimmed.strip_prefix('"') {
        let mut unescaped = String::with_capacity(rest.len());
        let mut chars = rest.chars().peekable();
        let mut closed = false;
        while let Some(ch) = chars.next() {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    unescaped.push('"');
                } else {
                    closed = true;
                    break;
                }
            } else {
                unescaped.push(ch);
            }
        }
        if !closed {
            return Err(Error::InvalidQuery {
                message: format!("unterminated quoted savepoint name in {ctx}"),
            });
        }
        if chars.peek().is_some() {
            return Err(Error::InvalidQuery {
                message: format!("unexpected trailing tokens in {ctx}: {trimmed:?}"),
            });
        }
        if unescaped.is_empty() {
            return Err(Error::InvalidQuery {
                message: format!("savepoint name cannot be empty in {ctx}"),
            });
        }
        return Ok(unescaped);
    }
    let bytes = trimmed.as_bytes();
    let valid_unquoted = bytes
        .first()
        .is_some_and(|&b| b.is_ascii_alphabetic() || b == b'_')
        && bytes[1..]
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || b == b'_' || b == b'$');
    if !valid_unquoted {
        return Err(Error::InvalidQuery {
            message: format!("invalid savepoint name in {ctx}: {trimmed:?}"),
        });
    }
    Ok(trimmed.to_ascii_lowercase())
}

fn parse_savepoint_command(raw: &str) -> Result<ControlCommand> {
    let rest = strip_leading_keyword(raw, "SAVEPOINT").ok_or_else(|| Error::InvalidQuery {
        message: format!("invalid SAVEPOINT statement: {raw}"),
    })?;
    Ok(ControlCommand::Savepoint(parse_savepoint_ident(
        rest,
        "SAVEPOINT",
    )?))
}

fn parse_release_command(raw: &str) -> Result<ControlCommand> {
    let mut rest = strip_leading_keyword(raw, "RELEASE").ok_or_else(|| Error::InvalidQuery {
        message: format!("invalid RELEASE statement: {raw}"),
    })?;
    if let Some(after) = strip_leading_keyword(rest, "SAVEPOINT") {
        rest = after;
    }
    Ok(ControlCommand::ReleaseSavepoint(parse_savepoint_ident(
        rest,
        "RELEASE SAVEPOINT",
    )?))
}

fn parse_rollback_command(words: &[&str], raw: &str) -> Result<ControlCommand> {
    match words.get(1..) {
        Some([]) | Some(["WORK"]) | Some(["TRANSACTION"]) => Ok(ControlCommand::Rollback),
        Some(["TO", ..]) | Some(["WORK" | "TRANSACTION", "TO", ..]) if words[0] == "ROLLBACK" => {
            let mut rest = strip_leading_keyword(raw, "ROLLBACK").unwrap_or("");
            if let Some(after) = strip_leading_keyword(rest, "WORK")
                .or_else(|| strip_leading_keyword(rest, "TRANSACTION"))
            {
                rest = after;
            }
            let mut rest =
                strip_leading_keyword(rest, "TO").ok_or_else(|| Error::InvalidQuery {
                    message: format!("invalid ROLLBACK TO SAVEPOINT statement: {raw}"),
                })?;
            if let Some(after) = strip_leading_keyword(rest, "SAVEPOINT") {
                rest = after;
            }
            Ok(ControlCommand::RollbackToSavepoint(parse_savepoint_ident(
                rest,
                "ROLLBACK TO SAVEPOINT",
            )?))
        }
        _ => Err(Error::Unsupported {
            message: format!("unsupported ROLLBACK/ABORT clause: {}", words.join(" ")),
        }),
    }
}

fn strip_leading_keyword<'a>(s: &'a str, kw: &str) -> Option<&'a str> {
    let trimmed = s.trim_start();
    if !trimmed
        .get(..kw.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(kw))
    {
        return None;
    }
    let rest = &trimmed[kw.len()..];
    if rest.is_empty() || rest.as_bytes()[0].is_ascii_whitespace() || rest.as_bytes()[0] == b'"' {
        Some(rest.trim_start())
    } else {
        None
    }
}

fn is_single_quoted_literal(v: &str, quote: u8) -> bool {
    let bytes = v.as_bytes();
    if bytes.len() < 2 || bytes[0] != quote || bytes[bytes.len() - 1] != quote {
        return false;
    }
    let mut i = 1;
    while i < bytes.len() {
        if bytes[i] == quote {
            if i + 1 < bytes.len() && bytes[i + 1] == quote {
                i += 2;
                continue;
            }
            return i == bytes.len() - 1;
        }
        i += 1;
    }
    false
}

fn unquote_guc_value(raw: &str) -> Option<String> {
    let v = raw.trim();
    if v.is_empty() || v.eq_ignore_ascii_case("DEFAULT") {
        return None;
    }
    if is_single_quoted_literal(v, b'\'') {
        return Some(v[1..v.len() - 1].replace("''", "'"));
    }
    if is_single_quoted_literal(v, b'"') {
        return Some(v[1..v.len() - 1].replace("\"\"", "\""));
    }
    // PostgreSQL `SET param = val1, val2, ...`: split on unquoted commas and unquote single-quoted
    // string elements while preserving double-quoted identifiers (e.g. `"$user", public`).
    let mut parts = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut chars = v.chars().peekable();
    while let Some(ch) = chars.next() {
        if let Some(q) = quote {
            cur.push(ch);
            if ch == q {
                if chars.peek() == Some(&q) {
                    cur.push(chars.next().expect("peeked"));
                } else {
                    quote = None;
                }
            }
        } else if ch == '\'' || ch == '"' {
            quote = Some(ch);
            cur.push(ch);
        } else if ch == ',' {
            parts.push(std::mem::take(&mut cur));
        } else {
            cur.push(ch);
        }
    }
    parts.push(cur);
    if parts.len() <= 1 {
        return Some(v.to_owned());
    }
    let normalized: Vec<String> = parts
        .into_iter()
        .map(|p| {
            let t = p.trim();
            if is_single_quoted_literal(t, b'\'') {
                t[1..t.len() - 1].replace("''", "'")
            } else {
                t.to_owned()
            }
        })
        .collect();
    Some(normalized.join(", "))
}

fn parse_set_command(words: &[&str], raw: &str) -> Result<ControlCommand> {
    let target = words.get(1).copied().unwrap_or("");
    if target == "TRANSACTION" {
        let rest = strip_leading_keyword(raw, "SET")
            .and_then(|s| strip_leading_keyword(s, "TRANSACTION"))
            .unwrap_or("");
        rizzdb_query::validate_transaction_modes(rest)?;
        return Ok(ControlCommand::Set {
            param: "transaction_isolation".to_owned(),
            value: Some("repeatable read".to_owned()),
            local: true,
        });
    }
    if target == "SESSION" && words.get(2).copied() == Some("CHARACTERISTICS") {
        let rest = strip_leading_keyword(raw, "SET")
            .and_then(|s| strip_leading_keyword(s, "SESSION"))
            .and_then(|s| strip_leading_keyword(s, "CHARACTERISTICS"))
            .and_then(|s| strip_leading_keyword(s, "AS"))
            .and_then(|s| strip_leading_keyword(s, "TRANSACTION"))
            .ok_or_else(|| Error::InvalidQuery {
                message: format!("invalid SET SESSION CHARACTERISTICS statement: {raw}"),
            })?;
        rizzdb_query::validate_transaction_modes(rest)?;
        return Ok(ControlCommand::Set {
            param: "default_transaction_isolation".to_owned(),
            value: Some("repeatable read".to_owned()),
            local: false,
        });
    }
    let mut rest = strip_leading_keyword(raw, "SET").unwrap_or("");
    let local = if let Some(after_local) = strip_leading_keyword(rest, "LOCAL") {
        rest = after_local;
        true
    } else {
        if let Some(after_session) = strip_leading_keyword(rest, "SESSION") {
            rest = after_session;
        }
        false
    };

    let (param, val_raw) = if let Some(after_tz) =
        strip_leading_keyword(rest, "TIME").and_then(|s| strip_leading_keyword(s, "ZONE"))
    {
        let after_op = after_tz
            .strip_prefix('=')
            .or_else(|| strip_leading_keyword(after_tz, "TO"))
            .unwrap_or(after_tz);
        ("timezone".to_owned(), after_op.trim())
    } else if let Some(after_names) = strip_leading_keyword(rest, "NAMES") {
        ("client_encoding".to_owned(), after_names.trim())
    } else {
        let eq_pos = rest.find('=');
        let ws_pos = rest.find(char::is_whitespace);
        let (p_raw, tail) = match (eq_pos, ws_pos) {
            (Some(e), Some(w)) if e < w => (&rest[..e], rest[e + 1..].trim()),
            (Some(e), None) => (&rest[..e], rest[e + 1..].trim()),
            (_, Some(w)) => {
                let p = &rest[..w];
                let after_p = rest[w..].trim_start();
                let tail = if let Some(s) = after_p.strip_prefix('=') {
                    s.trim()
                } else if let Some(s) = strip_leading_keyword(after_p, "TO") {
                    s.trim()
                } else {
                    return Err(Error::InvalidQuery {
                        message: format!("expected '=' or 'TO' in SET statement: {raw}"),
                    });
                };
                (p, tail)
            }
            (None, None) => {
                return Err(Error::InvalidQuery {
                    message: format!("incomplete SET statement: {raw}"),
                });
            }
        };
        (p_raw.trim().trim_matches('"').to_owned(), tail)
    };

    let value = unquote_guc_value(val_raw);
    // Validate parameter and value eagerly so unsupported SET fails cleanly at Parse or Simple Query.
    let mut probe = SessionGucs::default();
    probe.set_param(&param, value.as_deref())?;
    Ok(ControlCommand::Set {
        param,
        value,
        local,
    })
}

fn parse_reset_command(words: &[&str], raw: &str) -> Result<ControlCommand> {
    match words.get(1..) {
        Some(["ALL"]) => Ok(ControlCommand::Reset(None)),
        Some(["TIME", "ZONE"]) => Ok(ControlCommand::Reset(Some("timezone".to_owned()))),
        Some([param]) => {
            let name = raw
                .split_whitespace()
                .nth(1)
                .unwrap_or(param)
                .trim_matches('"')
                .to_owned();
            let mut probe = SessionGucs::default();
            probe.set_param(&name, None)?;
            Ok(ControlCommand::Reset(Some(name)))
        }
        _ => Err(Error::InvalidQuery {
            message: format!("invalid RESET statement: {raw}"),
        }),
    }
}

fn parse_show_command(words: &[&str], raw: &str) -> Result<ControlCommand> {
    match words.get(1..) {
        Some(["ALL"]) => Ok(ControlCommand::ShowAll),
        Some(["TIME", "ZONE"]) => Ok(ControlCommand::Show("TimeZone".to_owned())),
        Some(["TRANSACTION", "ISOLATION", "LEVEL"]) => {
            Ok(ControlCommand::Show("transaction_isolation".to_owned()))
        }
        Some([_]) => {
            let what = raw
                .split_whitespace()
                .nth(1)
                .unwrap_or("server_version")
                .trim_matches('"')
                .trim_end_matches(';');
            Ok(ControlCommand::Show(what.to_owned()))
        }
        _ => Err(Error::InvalidQuery {
            message: format!("invalid SHOW statement: {raw}"),
        }),
    }
}

fn parse_discard_command(words: &[&str]) -> Result<ControlCommand> {
    match words.get(1..) {
        Some(["ALL"]) => Ok(ControlCommand::Discard(DiscardKind::All)),
        Some(["PLANS"]) => Ok(ControlCommand::Discard(DiscardKind::Plans)),
        Some(["SEQUENCES"]) => Ok(ControlCommand::Discard(DiscardKind::Sequences)),
        Some(["TEMP" | "TEMPORARY"]) => Ok(ControlCommand::Discard(DiscardKind::Temp)),
        _ => Err(Error::InvalidQuery {
            message: format!("invalid DISCARD statement: {}", words.join(" ")),
        }),
    }
}

fn parse_close_command(words: &[&str], raw: &str) -> Result<ControlCommand> {
    match words.get(1..) {
        Some(["ALL"]) => Ok(ControlCommand::CloseAll),
        _ => Err(Error::Unsupported {
            message: format!("SQL cursors are not supported: {raw}"),
        }),
    }
}

/// Parses `BACKUP [DATABASE] TO '<path>'`.
fn parse_backup_dest(stmt: &str) -> Result<String> {
    let upper = stmt.to_ascii_uppercase();
    let rest = upper
        .strip_prefix("BACKUP")
        .ok_or_else(|| Error::InvalidQuery {
            message: "expected BACKUP".to_owned(),
        })?;
    let trimmed_offset = stmt.len() - rest.trim_start().len();
    let mut tail = &stmt[trimmed_offset..];
    if tail
        .get(..8)
        .is_some_and(|w| w.eq_ignore_ascii_case("DATABASE"))
        && tail
            .as_bytes()
            .get(8)
            .is_some_and(|b| b.is_ascii_whitespace())
    {
        tail = tail[8..].trim_start();
    }
    if !(tail.get(..2).is_some_and(|w| w.eq_ignore_ascii_case("TO"))
        && tail
            .as_bytes()
            .get(2)
            .is_some_and(|b| b.is_ascii_whitespace()))
    {
        return Err(Error::InvalidQuery {
            message: "syntax: BACKUP [DATABASE] TO '<directory>'".to_owned(),
        });
    }
    let path_tok = tail[2..].trim();
    if path_tok.len() >= 2 && path_tok.starts_with('\'') && path_tok.ends_with('\'') {
        let inner = path_tok[1..path_tok.len() - 1].replace("''", "'");
        if inner.is_empty() {
            return Err(Error::InvalidQuery {
                message: "BACKUP destination path cannot be empty".to_owned(),
            });
        }
        Ok(inner)
    } else {
        Err(Error::InvalidQuery {
            message: "BACKUP destination must be a single-quoted path literal".to_owned(),
        })
    }
}

/// Resolves and validates a `pgwire` `BACKUP TO '<dest>'` path against the configured
/// `backup_root`, blocking `..` traversal and symlinks escaping `backup_root`.
#[allow(clippy::disallowed_methods)] // filesystem canonicalization sits at server boundary (ADR-0011)
fn resolve_backup_dest(backup_root: Option<&Path>, dest: &str) -> Result<PathBuf> {
    let Some(root) = backup_root else {
        return Err(Error::Unsupported {
            message: "BACKUP over pgwire is disabled (configure ServerConfig::backup_root or --backup-root to enable)".to_owned(),
        });
    };
    if dest.contains('\0') {
        return Err(Error::InvalidValue {
            message: "BACKUP destination contains NUL byte".to_owned(),
        });
    }
    let raw = Path::new(dest);
    if raw.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(Error::InvalidValue {
            message: "BACKUP destination must not contain '..' components".to_owned(),
        });
    }
    let canon_root = std::fs::canonicalize(root).map_err(|e| crate::io_err("backup_root", e))?;
    let candidate = if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        canon_root.join(raw)
    };
    // Canonicalize the deepest existing ancestor to ensure no symlink escapes `canon_root`.
    let mut existing = candidate.as_path();
    let mut suffix_parts = Vec::new();
    while !existing.exists() {
        let Some(name) = existing.file_name() else {
            return Err(Error::InvalidValue {
                message: "BACKUP destination escapes configured backup_root".to_owned(),
            });
        };
        suffix_parts.push(name.to_os_string());
        let Some(parent) = existing.parent() else {
            return Err(Error::InvalidValue {
                message: "BACKUP destination escapes configured backup_root".to_owned(),
            });
        };
        existing = parent;
    }
    let mut resolved =
        std::fs::canonicalize(existing).map_err(|e| crate::io_err("backup_dest", e))?;
    if !resolved.starts_with(&canon_root) {
        return Err(Error::InvalidValue {
            message: "BACKUP destination escapes configured backup_root".to_owned(),
        });
    }
    for part in suffix_parts.into_iter().rev() {
        resolved.push(part);
    }
    Ok(resolved)
}

pub(super) fn execute_control(
    state: &mut SessionState,
    runtime: &ServerRuntime,
    cmd: &ControlCommand,
    result_formats: &[i16],
    in_multi_simple: bool,
) -> Result<PortalResult> {
    check_not_aborted(state, cmd.is_txn_end())?;

    match cmd {
        ControlCommand::Begin => match state.sql.begin_explicit()? {
            BeginOutcome::AlreadyInTransaction => Ok(PortalResult::NoticeAndCommand {
                code: "25001",
                notice: "there is already a transaction in progress",
                tag: "BEGIN".to_owned(),
            }),
            BeginOutcome::Promoted | BeginOutcome::Started => Ok(PortalResult::command("BEGIN")),
        },
        ControlCommand::Commit => {
            state.portals.clear();
            let outcome = state.sql.commit_explicit()?;
            let param_statuses = state.sql.gucs_mut().take_param_statuses();
            let tag = match outcome {
                CommitOutcome::RolledBackAborted => "ROLLBACK",
                CommitOutcome::Committed(_) | CommitOutcome::NoActiveTransaction => "COMMIT",
            };
            Ok(PortalResult::Command {
                tag: tag.to_owned(),
                param_statuses,
            })
        }
        ControlCommand::Rollback => {
            state.portals.clear();
            state.sql.rollback_explicit();
            let param_statuses = state.sql.gucs_mut().take_param_statuses();
            Ok(PortalResult::Command {
                tag: "ROLLBACK".to_owned(),
                param_statuses,
            })
        }
        ControlCommand::Savepoint(name) => {
            state.sql.savepoint(name)?;
            Ok(PortalResult::command("SAVEPOINT"))
        }
        ControlCommand::ReleaseSavepoint(name) => {
            state.sql.release_savepoint(name)?;
            let param_statuses = state.sql.gucs_mut().take_param_statuses();
            Ok(PortalResult::Command {
                tag: "RELEASE".to_owned(),
                param_statuses,
            })
        }
        ControlCommand::RollbackToSavepoint(name) => {
            state.sql.rollback_to_savepoint(name)?;
            state.portals.clear();
            let param_statuses = state.sql.gucs_mut().take_param_statuses();
            Ok(PortalResult::Command {
                tag: "ROLLBACK".to_owned(),
                param_statuses,
            })
        }
        ControlCommand::Set {
            param,
            value,
            local,
        } => {
            if *local && !state.sql.is_explicit_block() {
                return Ok(PortalResult::NoticeAndCommand {
                    code: "25P01",
                    notice: "SET LOCAL can only be used in transaction blocks",
                    tag: "SET".to_owned(),
                });
            }
            let action = if *local {
                GucAction::Local
            } else {
                GucAction::Set
            };
            let status =
                state
                    .sql
                    .gucs_mut()
                    .set_param_with_action(param, value.as_deref(), action)?;
            Ok(PortalResult::Command {
                tag: "SET".to_owned(),
                param_statuses: status.into_iter().collect(),
            })
        }
        ControlCommand::Reset(param) => {
            let param_statuses = match param {
                None => state.sql.gucs_mut().reset_all(),
                Some(name) => state
                    .sql
                    .gucs_mut()
                    .set_param(name, None)?
                    .into_iter()
                    .collect(),
            };
            Ok(PortalResult::Command {
                tag: "RESET".to_owned(),
                param_statuses,
            })
        }
        ControlCommand::Show(what) => {
            let val = state.sql.gucs().show_param(what, state.statement_timeout)?;
            let cols = vec![(what.to_ascii_lowercase(), DataType::Text)];
            let fmts = resolve_result_formats(&cols, result_formats);
            let rs = ResultSet::from_rows(cols, vec![vec![Value::text(&val)]]);
            Ok(PortalResult::Rows {
                rs,
                formats: fmts,
                cursor: 0,
                tag: "SHOW".to_owned(),
                mem: None,
            })
        }
        ControlCommand::ShowAll => {
            let cols = vec![
                ("name".to_owned(), DataType::Text),
                ("setting".to_owned(), DataType::Text),
                ("description".to_owned(), DataType::Text),
            ];
            let fmts = resolve_result_formats(&cols, result_formats);
            let rows = state
                .sql
                .gucs()
                .show_all(state.statement_timeout)
                .into_iter()
                .map(|(k, v, desc)| vec![Value::text(k), Value::text(&v), Value::text(desc)])
                .collect();
            let rs = ResultSet::from_rows(cols, rows);
            Ok(PortalResult::Rows {
                rs,
                formats: fmts,
                cursor: 0,
                tag: "SHOW".to_owned(),
                mem: None,
            })
        }
        ControlCommand::Deallocate(name) => match name {
            None => {
                state.clear_statements();
                Ok(PortalResult::command("DEALLOCATE ALL"))
            }
            Some(n) => {
                state.remove_statement(n);
                Ok(PortalResult::command("DEALLOCATE"))
            }
        },
        ControlCommand::Discard(kind) => match kind {
            DiscardKind::All => {
                if state.in_transaction() || in_multi_simple {
                    return Err(Error::InvalidQuery {
                        message: "DISCARD ALL cannot run inside a transaction block".to_owned(),
                    });
                }
                state.clear_statements();
                state.portals.clear();
                state.sql.reset_seq_state();
                let param_statuses = state.sql.gucs_mut().reset_all();
                Ok(PortalResult::Command {
                    tag: "DISCARD ALL".to_owned(),
                    param_statuses,
                })
            }
            DiscardKind::Plans => {
                state.clear_statements();
                Ok(PortalResult::command("DISCARD PLANS"))
            }
            DiscardKind::Sequences => {
                state.sql.reset_seq_state();
                Ok(PortalResult::command("DISCARD SEQUENCES"))
            }
            DiscardKind::Temp => Ok(PortalResult::command("DISCARD TEMP")),
        },
        ControlCommand::CloseAll => {
            state.portals.clear();
            Ok(PortalResult::command("CLOSE CURSOR"))
        }
        ControlCommand::Copy(_) => Err(Error::Unsupported {
            message: "COPY must be executed directly over the pgwire stream".to_owned(),
        }),
        ControlCommand::Backup(dest) => {
            if state.in_transaction() || in_multi_simple {
                return Err(Error::InvalidQuery {
                    message: "BACKUP cannot run inside a transaction block".to_owned(),
                });
            }
            let resolved = resolve_backup_dest(runtime.backup_root.as_deref(), dest)?;
            let vfs: Arc<dyn Vfs> = Arc::new(StdVfs::new(&resolved)?);
            // Post-creation canonicalization check against TOCTOU symlink races.
            #[allow(clippy::disallowed_methods)]
            if let Some(root) = runtime.backup_root.as_deref() {
                let canon_root =
                    std::fs::canonicalize(root).map_err(|e| crate::io_err("backup_root", e))?;
                let canon_dest = std::fs::canonicalize(&resolved)
                    .map_err(|e| crate::io_err("backup_dest", e))?;
                if !canon_dest.starts_with(&canon_root) {
                    return Err(Error::InvalidValue {
                        message: "BACKUP destination escapes configured backup_root".to_owned(),
                    });
                }
            }
            let report = runtime.engine.backup_cancellable(
                vfs,
                BackupOptions::default(),
                Some(state.cancel_flag.as_ref()),
            )?;
            let cols = vec![
                ("backup_ts".to_owned(), DataType::Int64),
                ("files".to_owned(), DataType::Int64),
                ("wal_segments".to_owned(), DataType::Int64),
                ("copied_bytes".to_owned(), DataType::Int64),
            ];
            let fmts = resolve_result_formats(&cols, result_formats);
            let rs = ResultSet::from_rows(
                cols,
                vec![vec![
                    Value::Int64(i64::try_from(report.backup_ts.get()).unwrap_or(i64::MAX)),
                    Value::Int64(i64::try_from(report.files).unwrap_or(i64::MAX)),
                    Value::Int64(i64::try_from(report.wal_segments).unwrap_or(i64::MAX)),
                    Value::Int64(i64::try_from(report.copied_bytes).unwrap_or(i64::MAX)),
                ]],
            );
            Ok(PortalResult::Rows {
                rs,
                formats: fmts,
                cursor: 0,
                tag: "BACKUP".to_owned(),
                mem: None,
            })
        }
        ControlCommand::Verify => {
            if !state.allow_maintenance {
                return Err(Error::Unsupported {
                    message: "maintenance statements (CHECKPOINT, COMPACT, VERIFY) over pgwire are disabled (configure ServerConfig::allow_maintenance or --allow-maintenance to enable)".to_owned(),
                });
            }
            if state.in_transaction() || in_multi_simple {
                return Err(Error::InvalidQuery {
                    message: "VERIFY cannot run inside a transaction block".to_owned(),
                });
            }
            let report = runtime
                .engine
                .verify_cancellable(VerifyOptions::default(), Some(state.cancel_flag.as_ref()))?;
            let cols = verify_result_columns();
            let fmts = resolve_result_formats(&cols, result_formats);
            let status = if report.is_ok() { "OK" } else { "FAILED" };
            let findings_text = if report.findings.is_empty() {
                String::new()
            } else {
                report
                    .findings
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            let rs = ResultSet::from_rows(
                cols,
                vec![vec![
                    Value::Text(status.into()),
                    Value::Int64(i64::try_from(report.manifest_n).unwrap_or(i64::MAX)),
                    Value::Int64(i64::try_from(report.files_checked).unwrap_or(i64::MAX)),
                    Value::Int64(i64::try_from(report.wal_segments_checked).unwrap_or(i64::MAX)),
                    Value::Int64(i64::try_from(report.tables_checked).unwrap_or(i64::MAX)),
                    Value::Int64(i64::try_from(report.indexes_checked).unwrap_or(i64::MAX)),
                    Value::Int64(i64::try_from(report.blobs_checked).unwrap_or(i64::MAX)),
                    Value::Int64(i64::try_from(report.bytes_checked).unwrap_or(i64::MAX)),
                    Value::Int64(i64::try_from(report.findings.len()).unwrap_or(i64::MAX)),
                    Value::Text(findings_text.into()),
                ]],
            );
            Ok(PortalResult::Rows {
                rs,
                formats: fmts,
                cursor: 0,
                tag: "VERIFY".to_owned(),
                mem: None,
            })
        }
    }
}

pub(super) fn verify_result_columns() -> Vec<(String, DataType)> {
    vec![
        ("status".to_owned(), DataType::Text),
        ("manifest_n".to_owned(), DataType::Int64),
        ("files_checked".to_owned(), DataType::Int64),
        ("wal_segments_checked".to_owned(), DataType::Int64),
        ("tables_checked".to_owned(), DataType::Int64),
        ("indexes_checked".to_owned(), DataType::Int64),
        ("blobs_checked".to_owned(), DataType::Int64),
        ("bytes_checked".to_owned(), DataType::Int64),
        ("findings_count".to_owned(), DataType::Int64),
        ("findings".to_owned(), DataType::Text),
    ]
}
