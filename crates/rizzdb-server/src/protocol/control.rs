//! Control-command parsing and execution (`BEGIN`/`COMMIT`/`ROLLBACK`/`SAVEPOINT`/`SET`/`SHOW`/`BACKUP`/`VERIFY`) (`ADR-0110`).

use std::sync::Arc;
use std::time::Instant;

use rizzdb_core::{DataType, Error, Result, Value};
#[cfg(unix)]
use rizzdb_log::StdVfs;
use rizzdb_query::{
    BeginOutcome, CommitOutcome, DiscardKind, GucAction, GucSqlCommand, ResultSet,
    check_maintenance_allowed, parse_guc_sql_command, peek_leading_sql_keyword,
    strip_leading_sql_comments, strip_sql_comments,
};
use rizzdb_txn::{BackupOptions, VerifyOptions};

use super::session::{ControlCommand, PortalResult, SessionState};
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
            kind: rizzdb_core::QueryErrorKind::Syntax,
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
            kind: rizzdb_core::QueryErrorKind::Syntax,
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
                let Some(ch) = target[i..].chars().next() else {
                    break;
                };
                out.push(ch);
                i += ch.len_utf8();
            }
        }
        if !closed || !target[i..].trim().is_empty() {
            return Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: format!("invalid DEALLOCATE statement name {target:?}"),
            });
        }
        if out.is_empty() {
            return Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: "zero-length delimited identifier at or near \"\"\"\"".to_owned(),
            });
        }
        return Ok(ControlCommand::Deallocate(Some(out)));
    }
    if target.split_whitespace().count() != 1 {
        return Err(Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: format!("invalid DEALLOCATE statement name {target:?}"),
        });
    }
    Ok(ControlCommand::Deallocate(Some(
        target.to_ascii_lowercase(),
    )))
}

/// Fast leading-keyword check so `handle_parse` only calls `parse_control_command` early when a
/// statement could actually end an aborted transaction or bypass memory pressure (avoiding double
/// parsing of `PREPARE`/`EXECUTE` bodies).
pub(super) fn might_be_txn_end_or_bypass(stmt: &str) -> bool {
    let trimmed = strip_leading_sql_comments(stmt).trim();
    if trimmed.is_empty() {
        return false;
    }
    let kw = peek_leading_sql_keyword(trimmed);
    kw.eq_ignore_ascii_case("COMMIT")
        || kw.eq_ignore_ascii_case("END")
        || kw.eq_ignore_ascii_case("ROLLBACK")
        || kw.eq_ignore_ascii_case("ABORT")
        || kw.eq_ignore_ascii_case("RELEASE")
        || kw.eq_ignore_ascii_case("DEALLOCATE")
        || kw.eq_ignore_ascii_case("DISCARD")
        || kw.eq_ignore_ascii_case("CLOSE")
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
    if first_raw.eq_ignore_ascii_case("PREPARE") {
        let parsed = rizzdb_query::parse_prepare_command(trimmed, usize::MAX)?;
        return Ok(Some(ControlCommand::Prepare(parsed)));
    }
    if first_raw.eq_ignore_ascii_case("EXECUTE") {
        let parsed = rizzdb_query::parse_execute_command(trimmed, usize::MAX)?;
        return Ok(Some(ControlCommand::Execute(parsed)));
    }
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
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: format!("control command exceeds maximum length ({max_len} bytes)"),
        });
    }
    if let Some(guc_cmd) = parse_guc_sql_command(trimmed)? {
        return Ok(Some(match guc_cmd {
            GucSqlCommand::Set {
                param,
                value,
                local,
            } => ControlCommand::Set {
                param,
                value,
                local,
            },
            GucSqlCommand::Reset(p) => ControlCommand::Reset(p),
            GucSqlCommand::Show(w) => ControlCommand::Show(w),
            GucSqlCommand::ShowAll => ControlCommand::ShowAll,
            GucSqlCommand::Discard(kind) => ControlCommand::Discard(kind),
        }));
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
        "DEALLOCATE" => parse_deallocate_command(clean).map(Some),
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
                kind: rizzdb_core::QueryErrorKind::Syntax,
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
    let mut read_only = None;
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
                read_only = Some(false);
                idx += 2;
                continue;
            }
            if next == "ONLY" {
                read_only = Some(true);
                idx += 2;
                continue;
            }
            return Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: format!("expected ONLY or WRITE after READ, found {next:?}"),
            });
        }
        if tok == "NOT" {
            let next = words
                .get(idx + 1)
                .copied()
                .unwrap_or("")
                .trim_end_matches(',');
            if next == "DEFERRABLE" {
                idx += 2;
                continue;
            }
            return Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: format!("expected DEFERRABLE after NOT, found {next:?}"),
            });
        }
        if tok == "DEFERRABLE" {
            return Err(Error::Unsupported {
                message: "DEFERRABLE transactions are not supported".to_owned(),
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
    Ok(ControlCommand::Begin { read_only })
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
            kind: rizzdb_core::QueryErrorKind::Syntax,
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
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: format!("unterminated quoted savepoint name in {ctx}"),
            });
        }
        if chars.peek().is_some() {
            return Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: format!("unexpected trailing tokens in {ctx}: {trimmed:?}"),
            });
        }
        if unescaped.is_empty() {
            return Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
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
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: format!("invalid savepoint name in {ctx}: {trimmed:?}"),
        });
    }
    Ok(trimmed.to_ascii_lowercase())
}

fn parse_savepoint_command(raw: &str) -> Result<ControlCommand> {
    let rest = strip_leading_keyword(raw, "SAVEPOINT").ok_or_else(|| Error::InvalidQuery {
        kind: rizzdb_core::QueryErrorKind::Syntax,
        message: format!("invalid SAVEPOINT statement: {raw}"),
    })?;
    Ok(ControlCommand::Savepoint(parse_savepoint_ident(
        rest,
        "SAVEPOINT",
    )?))
}

fn parse_release_command(raw: &str) -> Result<ControlCommand> {
    let mut rest = strip_leading_keyword(raw, "RELEASE").ok_or_else(|| Error::InvalidQuery {
        kind: rizzdb_core::QueryErrorKind::Syntax,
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
                    kind: rizzdb_core::QueryErrorKind::Syntax,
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
            kind: rizzdb_core::QueryErrorKind::Syntax,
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
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: "syntax: BACKUP [DATABASE] TO '<directory>'".to_owned(),
        });
    }
    let path_tok = tail[2..].trim();
    if path_tok.len() >= 2 && path_tok.starts_with('\'') && path_tok.ends_with('\'') {
        let mut inner = String::with_capacity(path_tok.len() - 2);
        let mut chars = path_tok[1..path_tok.len() - 1].chars();
        while let Some(ch) = chars.next() {
            if ch == '\'' {
                if chars.next() == Some('\'') {
                    inner.push('\'');
                } else {
                    return Err(Error::InvalidQuery {
                        kind: rizzdb_core::QueryErrorKind::Syntax,
                        message: "BACKUP destination must be a single-quoted path literal"
                            .to_owned(),
                    });
                }
            } else {
                inner.push(ch);
            }
        }
        if inner.is_empty() {
            return Err(Error::InvalidQuery {
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: "BACKUP destination path cannot be empty".to_owned(),
            });
        }
        Ok(inner)
    } else {
        Err(Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: "BACKUP destination must be a single-quoted path literal".to_owned(),
        })
    }
}

pub(super) fn execute_control(
    state: &mut SessionState,
    runtime: &ServerRuntime,
    cmd: &ControlCommand,
    result_formats: &[i16],
    in_multi_simple: bool,
    implicit_eligible: bool,
    deadline: Option<Instant>,
) -> Result<PortalResult> {
    check_not_aborted(state, cmd.is_txn_end())?;

    match cmd {
        ControlCommand::Begin { read_only } => {
            match state.sql.begin_explicit_with_mode(*read_only)? {
                BeginOutcome::AlreadyInTransaction => Ok(PortalResult::NoticeAndCommand {
                    code: "25001",
                    notice: "there is already a transaction in progress",
                    tag: "BEGIN".to_owned(),
                }),
                BeginOutcome::Promoted | BeginOutcome::Started => {
                    Ok(PortalResult::command("BEGIN"))
                }
            }
        }
        ControlCommand::Commit => {
            state.portals.clear();
            let outcome = state.sql.commit_explicit()?;
            let param_statuses = state.sql.take_param_statuses();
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
            let param_statuses = state.sql.take_param_statuses();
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
            let param_statuses = state.sql.take_param_statuses();
            Ok(PortalResult::Command {
                tag: "RELEASE".to_owned(),
                param_statuses,
            })
        }
        ControlCommand::RollbackToSavepoint(name) => {
            state.sql.rollback_to_savepoint(name)?;
            state.portals.clear();
            let param_statuses = state.sql.take_param_statuses();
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
            state.sql.ensure_implicit(implicit_eligible)?;
            let action = if *local {
                GucAction::Local
            } else {
                GucAction::Set
            };
            let status = state.sql.set_guc(param, value.as_deref(), action)?;
            Ok(PortalResult::Command {
                tag: "SET".to_owned(),
                param_statuses: status.into_iter().collect(),
            })
        }
        ControlCommand::Reset(param) => {
            state.sql.ensure_implicit(implicit_eligible)?;
            let param_statuses = match param {
                None => state.sql.reset_all_gucs(),
                Some(name) => state.sql.reset_guc(name)?.into_iter().collect(),
            };
            Ok(PortalResult::Command {
                tag: "RESET".to_owned(),
                param_statuses,
            })
        }
        ControlCommand::Show(what) => {
            let val = state.sql.gucs().show_param(what)?;
            let cols = vec![(what.to_ascii_lowercase(), DataType::Text)];
            let fmts = resolve_result_formats(&cols, result_formats);
            let rs = ResultSet::from_rows(cols, vec![vec![Value::text(&val)]]);
            Ok(PortalResult::Rows {
                rs,
                formats: fmts,
                cursor: 0,
                tag: "SHOW".to_owned(),
                enums: Default::default(),
                mem: None,
                session_mem: None,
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
                .show_all()
                .into_iter()
                .map(|(k, v, desc)| vec![Value::text(k), Value::text(&v), Value::text(desc)])
                .collect();
            let rs = ResultSet::from_rows(cols, rows);
            Ok(PortalResult::Rows {
                rs,
                formats: fmts,
                cursor: 0,
                tag: "SHOW".to_owned(),
                enums: Default::default(),
                mem: None,
                session_mem: None,
            })
        }
        ControlCommand::Deallocate(name) => match name {
            None => {
                state.clear_statements();
                Ok(PortalResult::command("DEALLOCATE ALL"))
            }
            Some(n) => {
                if !state.remove_statement(n) {
                    return Err(Error::InvalidQuery {
                        kind: rizzdb_core::QueryErrorKind::InvalidSqlStatementName,
                        message: format!("prepared statement \"{n}\" does not exist"),
                    });
                }
                Ok(PortalResult::command("DEALLOCATE"))
            }
        },
        ControlCommand::Prepare(parsed) => {
            super::prepared::execute_prepare(state, parsed, deadline)
        }
        ControlCommand::Execute(parsed) => super::prepared::execute_sql_prepared_control(
            state,
            runtime,
            parsed,
            result_formats,
            in_multi_simple,
            implicit_eligible,
            deadline,
        ),
        ControlCommand::Discard(kind) => match kind {
            DiscardKind::All => {
                if state.in_transaction() || in_multi_simple {
                    return Err(Error::InvalidQuery {
                        kind: rizzdb_core::QueryErrorKind::ActiveSqlTransaction,
                        message: "DISCARD ALL cannot run inside a transaction block".to_owned(),
                    });
                }
                state.clear_statements();
                state.portals.clear();
                state.sql.reset_seq_state();
                let param_statuses = state.sql.reset_all_gucs();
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
            check_maintenance_allowed(state.allow_maintenance)?;
            if state.sql.gucs().effective_transaction_read_only() {
                return Err(Error::ReadOnlyTransaction);
            }
            if state.in_transaction() || in_multi_simple {
                return Err(Error::InvalidQuery {
                    kind: rizzdb_core::QueryErrorKind::ActiveSqlTransaction,
                    message: "BACKUP cannot run inside a transaction block".to_owned(),
                });
            }
            let Some(root) = runtime.backup_root.as_deref() else {
                return Err(Error::Unsupported {
                    message: "BACKUP over pgwire is disabled (configure ServerConfig::backup_root or --backup-root to enable)".to_owned(),
                });
            };
            let (_active_query, check_cancel) = enter_maintenance_control_query(state, deadline);
            check_cancel()?;
            #[cfg(unix)]
            let report = {
                let (vfs, mut cleanup) = StdVfs::open_confined_backup_dir(root, dest)?;
                let check_cancel_ref = || check_cancel();
                let report = runtime.engine.backup_with_cancel(
                    Arc::new(vfs),
                    BackupOptions::default(),
                    &check_cancel_ref,
                )?;
                cleanup.disarm();
                report
            };
            #[cfg(not(unix))]
            let report: rizzdb_txn::BackupReport = {
                let _ = (root, dest, check_cancel);
                return Err(Error::Unsupported {
                    message: "BACKUP over pgwire is supported only on Unix".to_owned(),
                });
            };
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
                enums: Default::default(),
                mem: None,
                session_mem: None,
            })
        }
        ControlCommand::Verify => {
            check_maintenance_allowed(state.allow_maintenance)?;
            if state.sql.gucs().effective_transaction_read_only() {
                return Err(Error::ReadOnlyTransaction);
            }
            if state.in_transaction() || in_multi_simple {
                return Err(Error::InvalidQuery {
                    kind: rizzdb_core::QueryErrorKind::ActiveSqlTransaction,
                    message: "VERIFY cannot run inside a transaction block".to_owned(),
                });
            }
            let (_active_query, check_cancel) = enter_maintenance_control_query(state, deadline);
            check_cancel()?;
            let report = runtime.engine.verify_with_cancel(
                VerifyOptions::default(),
                Some(Arc::clone(&state.cancel_flag)),
                check_cancel,
            )?;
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
                enums: Default::default(),
                mem: None,
                session_mem: None,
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

fn enter_maintenance_control_query(
    state: &SessionState,
    deadline: Option<Instant>,
) -> (
    crate::pressure::ActiveQueryGuard,
    Arc<dyn Fn() -> Result<()> + Send + Sync>,
) {
    let stmt = super::simple::session_statement(state, deadline);
    let active_query = state
        .pressure
        .enter_query(state.pid, state.cancel_slot.clone(), stmt, 0);
    let shutdown = Arc::clone(&state.shutdown);
    let cancel_flag = Arc::clone(&state.cancel_flag);
    let cancel_slot = state.cancel_slot.clone();
    let check_cancel = Arc::new(move || -> Result<()> {
        // Check shutdown first: fast shutdown sets `shutdown` and also triggers
        // `CancelReason::UserRequest` on active cancel slots.
        if shutdown.load(std::sync::atomic::Ordering::Acquire) {
            return Err(Error::cancelled(rizzdb_core::CancelKind::Shutdown));
        }
        if cancel_flag.load(std::sync::atomic::Ordering::Acquire) {
            return Err(match cancel_slot.reason() {
                crate::CancelReason::MemoryPressure => Error::query_cancelled(
                    rizzdb_core::CancelKind::MemoryPressure,
                    crate::CancelReason::MemoryPressure.message(),
                ),
                crate::CancelReason::StatementTimeout => {
                    Error::cancelled(rizzdb_core::CancelKind::StatementTimeout)
                }
                crate::CancelReason::None | crate::CancelReason::UserRequest => {
                    if shutdown.load(std::sync::atomic::Ordering::Acquire) {
                        Error::cancelled(rizzdb_core::CancelKind::Shutdown)
                    } else {
                        Error::cancelled(rizzdb_core::CancelKind::UserRequest)
                    }
                }
            });
        }
        if deadline.is_some_and(|dl| crate::clock::now() >= dl) {
            return Err(Error::cancelled(rizzdb_core::CancelKind::StatementTimeout));
        }
        Ok(())
    });
    (active_query, check_cancel)
}

#[cfg(test)]
mod tests {
    use super::parse_backup_dest;

    #[test]
    fn parse_backup_dest_rejects_unescaped_interior_quotes() {
        assert_eq!(
            parse_backup_dest("BACKUP TO '/tmp/bkp'").unwrap(),
            "/tmp/bkp"
        );
        assert_eq!(
            parse_backup_dest("BACKUP DATABASE TO '/tmp/it''s-ok'").unwrap(),
            "/tmp/it's-ok"
        );
        assert!(parse_backup_dest("BACKUP TO 'a' 'b'").is_err());
        assert!(parse_backup_dest("BACKUP TO 'a'b'").is_err());
        assert!(parse_backup_dest("BACKUP TO ''").is_err());
    }
}
