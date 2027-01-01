//! Unified SQL GUC / control command parsing (`SET`, `RESET`, `SHOW`, `DISCARD`, transaction mode
//! validation, startup `options` parsing, and `allow_maintenance` gating) shared between embedded
//! `rizzdb::Connection` and `rizzdb-server` (`docs/internals/mvcc-and-transactions.md`, `docs/internals/server-and-security.md`).

use rizzdb_core::{Error, Result};

use crate::SessionGucs;

/// Target of a PostgreSQL `DISCARD` command, shared between embedded `Connection` and
/// `rizzdb-server` (`docs/internals/server-and-security.md`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiscardKind {
    /// `DISCARD ALL`
    All,
    /// `DISCARD PLANS`
    Plans,
    /// `DISCARD SEQUENCES`
    Sequences,
    /// `DISCARD TEMP` / `DISCARD TEMPORARY`
    Temp,
}

/// Parsed SQL session GUC / `DISCARD` control command shared by `rizzdb::Connection` and
/// `rizzdb-server` (`docs/internals/server-and-security.md`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GucSqlCommand {
    /// `SET [SESSION | LOCAL] <param> (= | TO) <value | DEFAULT>` (plus `SET TRANSACTION`,
    /// `SET SESSION CHARACTERISTICS AS TRANSACTION`, `SET TIME ZONE`, `SET NAMES`).
    Set {
        /// Parameter name.
        param: String,
        /// `None` means `DEFAULT`.
        value: Option<String>,
        /// `true` for `SET LOCAL` / `SET TRANSACTION`.
        local: bool,
    },
    /// `RESET { ALL | <param> }`.
    Reset(Option<String>),
    /// `SHOW <param>`.
    Show(String),
    /// `SHOW ALL`.
    ShowAll,
    /// `DISCARD { ALL | PLANS | SEQUENCES | TEMP }`.
    Discard(DiscardKind),
}

/// Uniform `allow_maintenance` gate returning [`Error::PermissionDenied`] (SQLSTATE `42501`) for
/// `CHECKPOINT`, `COMPACT`, `VERIFY`, and `BACKUP` when maintenance statements are disabled
/// (`docs/internals/storage-and-wal.md`, `ADR-0105`).
pub fn check_maintenance_allowed(allow_maintenance: bool) -> Result<()> {
    if !allow_maintenance {
        return Err(Error::PermissionDenied {
            message: "maintenance statements (CHECKPOINT, COMPACT, VERIFY, BACKUP) over pgwire are disabled (configure ServerConfig::allow_maintenance or --allow-maintenance to enable)".to_owned(),
        });
    }
    Ok(())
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

/// Parses a `SET` / `RESET` / `SHOW` / `DISCARD` SQL statement into [`GucSqlCommand`], returning
/// `Ok(None)` when `sql` starts with any other keyword. Validates `SET`/`RESET` parameters eagerly
/// against [`SessionGucs`] so both embedded `Connection` and `rizzdb-server` obey identical GUC
/// parsing and validation rules.
pub fn parse_guc_sql_command(sql: &str) -> Result<Option<GucSqlCommand>> {
    let trimmed = crate::strip_leading_sql_comments(sql)
        .trim()
        .trim_end_matches(';')
        .trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let first_raw = crate::peek_leading_sql_keyword(trimmed);
    if !(first_raw.eq_ignore_ascii_case("SET")
        || first_raw.eq_ignore_ascii_case("RESET")
        || first_raw.eq_ignore_ascii_case("SHOW")
        || first_raw.eq_ignore_ascii_case("DISCARD"))
    {
        return Ok(None);
    }
    let clean_owned = crate::strip_sql_comments(trimmed)?;
    let clean = clean_owned.trim().trim_end_matches(';').trim();
    let upper = clean.to_ascii_uppercase();
    let words: Vec<&str> = upper.split_whitespace().collect();
    match words.first().copied() {
        Some("SET") => parse_set_guc_command(&words, clean).map(Some),
        Some("RESET") => parse_reset_guc_command(&words, clean).map(Some),
        Some("SHOW") => parse_show_guc_command(&words, clean).map(Some),
        Some("DISCARD") => parse_discard_guc_command(&words).map(Some),
        _ => Ok(None),
    }
}

fn parse_set_guc_command(words: &[&str], raw: &str) -> Result<GucSqlCommand> {
    let target = words.get(1).copied().unwrap_or("");
    if target == "TRANSACTION" {
        let rest = strip_leading_keyword(raw, "SET")
            .and_then(|s| strip_leading_keyword(s, "TRANSACTION"))
            .unwrap_or("");
        let modes = validate_transaction_modes(rest)?;
        if let Some(ro) = modes.read_only {
            return Ok(GucSqlCommand::Set {
                param: "transaction_read_only".to_owned(),
                value: Some(if ro { "on" } else { "off" }.to_owned()),
                local: true,
            });
        }
        return Ok(GucSqlCommand::Set {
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
                kind: rizzdb_core::QueryErrorKind::Syntax,
                message: format!("invalid SET SESSION CHARACTERISTICS statement: {raw}"),
            })?;
        let modes = validate_transaction_modes(rest)?;
        if let Some(ro) = modes.read_only {
            return Ok(GucSqlCommand::Set {
                param: "default_transaction_read_only".to_owned(),
                value: Some(if ro { "on" } else { "off" }.to_owned()),
                local: false,
            });
        }
        return Ok(GucSqlCommand::Set {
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
                        kind: rizzdb_core::QueryErrorKind::Syntax,
                        message: format!("expected '=' or 'TO' in SET statement: {raw}"),
                    });
                };
                (p, tail)
            }
            (None, None) => {
                return Err(Error::InvalidQuery {
                    kind: rizzdb_core::QueryErrorKind::Syntax,
                    message: format!("incomplete SET statement: {raw}"),
                });
            }
        };
        (p_raw.trim().trim_matches('"').to_owned(), tail)
    };

    let value = if param.eq_ignore_ascii_case("timezone") || param.eq_ignore_ascii_case("time zone")
    {
        parse_set_timezone_value(val_raw)?
    } else {
        unquote_guc_value(val_raw)
    };
    let mut probe = SessionGucs::default();
    probe.set_param(&param, value.as_deref())?;
    Ok(GucSqlCommand::Set {
        param,
        value,
        local,
    })
}

/// Parses the value part of `SET [LOCAL|SESSION] TIME ZONE <val>` or `SET timezone = <val>`
/// (`docs/internals/sql-and-types.md`):
/// - `LOCAL` / `DEFAULT` → `Ok(None)`
/// - `INTERVAL '<spec>' [HOUR TO MINUTE | ...]` → ISO east-of-UTC offset normalized to PG POSIX
///   `<-05>+05` / `<+05:30>-05:30`
/// - unquoted number (`-5`, `5.5`, `+2`) → ISO east-of-UTC hours normalized to PG POSIX spelling
/// - quoted string or identifier → POSIX/IANA string passed through to [`rizzdb_core::TimeZone::parse`].
fn parse_set_timezone_value(val_raw: &str) -> Result<Option<String>> {
    let v = val_raw.trim();
    if v.is_empty() || v.eq_ignore_ascii_case("DEFAULT") || v.eq_ignore_ascii_case("LOCAL") {
        return Ok(None);
    }
    if let Some(after_iv) = strip_leading_keyword(v, "INTERVAL") {
        // Extract the single-quoted interval string (allowing optional SQL trailing qualifiers
        // like `HOUR TO MINUTE` / `HOUR TO SECOND`).
        let bytes = after_iv.as_bytes();
        if bytes.first() != Some(&b'\'') {
            return Err(Error::InvalidParameterValue {
                message: format!("invalid value for parameter \"TimeZone\": {v:?}"),
            });
        }
        let mut end = 1usize;
        let mut raw_str = String::new();
        let mut closed = false;
        while end < bytes.len() {
            if bytes[end] == b'\'' {
                if end + 1 < bytes.len() && bytes[end + 1] == b'\'' {
                    raw_str.push('\'');
                    end += 2;
                    continue;
                }
                closed = true;
                break;
            }
            let ch = after_iv[end..].chars().next().expect("valid utf8");
            raw_str.push(ch);
            end += ch.len_utf8();
        }
        if !closed {
            return Err(Error::InvalidParameterValue {
                message: format!("invalid value for parameter \"TimeZone\": {v:?}"),
            });
        }
        let iv =
            rizzdb_core::Interval::parse(&raw_str).map_err(|_| Error::InvalidParameterValue {
                message: format!("invalid value for parameter \"TimeZone\": {v:?}"),
            })?;
        if iv.months() != 0 || iv.days() != 0 {
            return Err(Error::InvalidParameterValue {
                message: format!("invalid value for parameter \"TimeZone\": {v:?}"),
            });
        }
        let secs =
            i32::try_from(iv.micros() / 1_000_000).map_err(|_| Error::InvalidParameterValue {
                message: format!("time zone displacement out of range: {v:?}"),
            })?;
        let tz = rizzdb_core::TimeZone::from_iso_offset_secs(secs)?;
        return Ok(Some(tz.name().to_owned()));
    }
    if !v.starts_with('\'')
        && !v.starts_with('"')
        && let Ok(hours) = v.parse::<f64>()
        && hours.is_finite()
    {
        let secs_f = (hours * 3600.0).round();
        if secs_f.abs() > f64::from(rizzdb_core::MAX_PG_TZ_OFFSET_SECS) {
            return Err(Error::InvalidParameterValue {
                message: format!("time zone displacement out of range: {v:?}"),
            });
        }
        #[allow(clippy::cast_possible_truncation)]
        let secs = secs_f as i32;
        let tz = rizzdb_core::TimeZone::from_iso_offset_secs(secs)?;
        return Ok(Some(tz.name().to_owned()));
    }
    Ok(unquote_guc_value(v))
}

fn parse_reset_guc_command(words: &[&str], raw: &str) -> Result<GucSqlCommand> {
    match words.get(1..) {
        Some(["ALL"]) => Ok(GucSqlCommand::Reset(None)),
        Some(["TIME", "ZONE"]) => Ok(GucSqlCommand::Reset(Some("timezone".to_owned()))),
        Some([param]) => {
            let name = raw
                .split_whitespace()
                .nth(1)
                .unwrap_or(param)
                .trim_matches('"')
                .to_owned();
            let mut probe = SessionGucs::default();
            probe.set_param(&name, None)?;
            Ok(GucSqlCommand::Reset(Some(name)))
        }
        _ => Err(Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: format!("invalid RESET statement: {raw}"),
        }),
    }
}

fn parse_show_guc_command(words: &[&str], raw: &str) -> Result<GucSqlCommand> {
    match words.get(1..) {
        Some(["ALL"]) => Ok(GucSqlCommand::ShowAll),
        Some(["TIME", "ZONE"]) => Ok(GucSqlCommand::Show("TimeZone".to_owned())),
        Some(["TRANSACTION", "ISOLATION", "LEVEL"]) => {
            Ok(GucSqlCommand::Show("transaction_isolation".to_owned()))
        }
        Some([_]) => {
            let what = raw
                .split_whitespace()
                .nth(1)
                .unwrap_or("server_version")
                .trim_matches('"')
                .trim_end_matches(';');
            Ok(GucSqlCommand::Show(what.to_owned()))
        }
        _ => Err(Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: format!("invalid SHOW statement: {raw}"),
        }),
    }
}

fn parse_discard_guc_command(words: &[&str]) -> Result<GucSqlCommand> {
    match words.get(1..) {
        Some(["ALL"]) => Ok(GucSqlCommand::Discard(DiscardKind::All)),
        Some(["PLANS"]) => Ok(GucSqlCommand::Discard(DiscardKind::Plans)),
        Some(["SEQUENCES"]) => Ok(GucSqlCommand::Discard(DiscardKind::Sequences)),
        Some(["TEMP" | "TEMPORARY"]) => Ok(GucSqlCommand::Discard(DiscardKind::Temp)),
        _ => Err(Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: format!("invalid DISCARD statement: {}", words.join(" ")),
        }),
    }
}

/// Parses PostgreSQL startup `options` strings (`-c name=value`, `-cname=value`, `--name=value`)
/// into `(name, value)` pairs, respecting backslash escapes (matching `pg_split_opts`).
pub(crate) fn parse_pg_startup_options(raw: &str) -> Vec<(String, String)> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut in_token = false;
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(next) = chars.next() {
                cur.push(next);
                in_token = true;
            }
        } else if c.is_ascii_whitespace() {
            if in_token {
                tokens.push(std::mem::take(&mut cur));
                in_token = false;
            }
        } else {
            cur.push(c);
            in_token = true;
        }
    }
    if in_token {
        tokens.push(cur);
    }

    let mut out = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        let tok = &tokens[i];
        if tok == "-c" {
            if let Some(next) = tokens.get(i + 1)
                && let Some((k, v)) = next.split_once('=')
            {
                out.push((k.trim().to_owned(), v.trim().to_owned()));
            }
            i += 2;
        } else if let Some(rest) = tok.strip_prefix("-c") {
            if let Some((k, v)) = rest.split_once('=') {
                out.push((k.trim().to_owned(), v.trim().to_owned()));
            }
            i += 1;
        } else if let Some(rest) = tok.strip_prefix("--") {
            if let Some((k, v)) = rest.split_once('=') {
                out.push((k.trim().to_owned(), v.trim().to_owned()));
            }
            i += 1;
        } else {
            i += 1;
        }
    }
    out
}

/// Parsed transaction mode options from `SET TRANSACTION ...` /
/// `SET SESSION CHARACTERISTICS AS TRANSACTION ...`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ParsedTxnModes {
    /// `Some(true)` for `READ ONLY`, `Some(false)` for `READ WRITE`, `None` if unspecified.
    pub read_only: Option<bool>,
}

/// Validates a comma-separated list of PostgreSQL transaction modes (from `SET TRANSACTION ...` or
/// `SET SESSION CHARACTERISTICS AS TRANSACTION ...`), accepting `ISOLATION LEVEL REPEATABLE READ`,
/// `READ ONLY`, `READ WRITE`, and `NOT DEFERRABLE`, and rejecting all other isolation levels or
/// `DEFERRABLE` with [`Error::Unsupported`] (`0A000`).
pub fn validate_transaction_modes(raw: &str) -> Result<ParsedTxnModes> {
    let trimmed = raw.trim().trim_end_matches(';').trim();
    if trimmed.is_empty() {
        return Err(Error::InvalidQuery {
            kind: rizzdb_core::QueryErrorKind::Syntax,
            message: "expected transaction mode after TRANSACTION".to_owned(),
        });
    }
    let mut modes = ParsedTxnModes::default();
    for part in trimmed.split(',') {
        let words: Vec<String> = part
            .split_whitespace()
            .map(str::to_ascii_uppercase)
            .collect();
        let refs: Vec<&str> = words.iter().map(String::as_str).collect();
        match refs.as_slice() {
            ["ISOLATION", "LEVEL", "REPEATABLE", "READ"] | ["NOT", "DEFERRABLE"] => {}
            ["READ", "WRITE"] => {
                modes.read_only = Some(false);
            }
            ["READ", "ONLY"] => {
                modes.read_only = Some(true);
            }
            ["ISOLATION", "LEVEL", ..] | ["DEFERRABLE"] => {
                return Err(Error::Unsupported {
                    message: format!(
                        "unsupported transaction mode {part:?} (only REPEATABLE READ / READ ONLY / READ WRITE is supported)"
                    ),
                });
            }
            _ => {
                return Err(Error::InvalidQuery {
                    kind: rizzdb_core::QueryErrorKind::Syntax,
                    message: format!("invalid transaction mode: {part:?}"),
                });
            }
        }
    }
    Ok(modes)
}
