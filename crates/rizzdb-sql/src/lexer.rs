//! SQL tokenizer.

#![deny(
    clippy::indexing_slicing,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable,
    clippy::arithmetic_side_effects
)]

#[cfg(not(feature = "std"))]
#[allow(unused_imports)]
use crate::alloc_prelude::*;

use rizzdb_core::{Error, Result};

use crate::limits::Limit;

/// A single lexical token.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Token {
    /// Unquoted identifier or keyword (preserved in original case for column aliases;
    /// keyword matching is ASCII case-insensitive).
    Ident(String),
    /// Double-quoted identifier (`"my col"`).
    QuotedIdent(String),
    /// Integer literal (unsigned magnitude; unary `-` and `i64::MIN` handled in parser).
    Int(u64),
    /// Floating-point literal with exponent (`1e5`, `1.5e-3`).
    Float(f64),
    /// Fixed-point decimal literal (`123.45`), preserving exact base-10 text.
    Decimal(String),
    /// Single-quoted string literal (`'hello'`, `''` escapes `'`).
    Str(String),
    /// `(`
    LParen,
    /// `)`
    RParen,
    /// `[`
    LBracket,
    /// `]`
    RBracket,
    /// `,`
    Comma,
    /// `.`
    Dot,
    /// `;`
    Semicolon,
    /// `*`
    Star,
    /// `+`
    Plus,
    /// `-`
    Minus,
    /// `->` (JSON extract)
    Arrow,
    /// `->>` (JSON extract as text)
    ArrowText,
    /// `#>` (JSONB path extract)
    HashArrow,
    /// `#>>` (JSONB path extract as text)
    HashArrowText,
    /// `#-` (JSONB delete path)
    HashMinus,
    /// `@>` (JSONB / array contains)
    AtGt,
    /// `<@` (JSONB / array contained by)
    LtAt,
    /// `?` (JSONB key/element exists)
    Question,
    /// `?|` (JSONB any key/element exists)
    QuestionPipe,
    /// `?&` (JSONB all keys/elements exist)
    QuestionAmp,
    /// `::` (PostgreSQL-style type cast)
    DoubleColon,
    /// `/`
    Slash,
    /// `%`
    Percent,
    /// `||` (string/array/jsonb concatenation)
    Concat,
    /// `&` (bitwise AND)
    Amp,
    /// `|` (bitwise OR)
    Pipe,
    /// `#` (bitwise XOR)
    Hash,
    /// `<<` (bitwise shift left)
    Shl,
    /// `>>` (bitwise shift right)
    Shr,
    /// `=`
    Eq,
    /// `<>` or `!=`
    Ne,
    /// `<`
    Lt,
    /// `<=`
    Le,
    /// `>`
    Gt,
    /// `>=`
    Ge,
    /// `~` (POSIX regex match, case-sensitive)
    Tilde,
    /// `!~` (negated POSIX regex match, case-sensitive)
    NotTilde,
    /// `~*` (POSIX regex match, case-insensitive)
    TildeStar,
    /// `!~*` (negated POSIX regex match, case-insensitive)
    NotTildeStar,
    /// Positional parameter placeholder (`$1`, `$2`, ...; 1-based).
    Param(usize),
}

fn lex_err(msg: impl Into<String>) -> Error {
    Error::InvalidQuery {
        kind: rizzdb_core::QueryErrorKind::Syntax,
        message: msg.into(),
    }
}

#[inline]
fn next_char_at(sql: &str, idx: usize) -> Result<char> {
    sql.get(idx..)
        .and_then(|s| s.chars().next())
        .ok_or_else(|| lex_err("unexpected end of SQL input"))
}

#[inline]
fn str_slice(sql: &str, start: usize, end: usize) -> Result<&str> {
    sql.get(start..end)
        .ok_or_else(|| lex_err("invalid SQL byte slice boundary"))
}

/// Tokenizes `sql` into a flat token stream with byte spans `(token, start, end)`, capped at
/// [`Limit::Tokens`].
pub(crate) fn tokenize_spanned(sql: &str) -> Result<Vec<(Token, usize, usize)>> {
    tokenize_spanned_with_limit(sql, Limit::Tokens.max())
}

/// Tokenizes `sql` into a flat token stream with byte spans `(token, start, end)`, rejecting any
/// statement that exceeds `max_tokens` tokens before allocating further token entries.
pub(crate) fn tokenize_spanned_with_limit(
    sql: &str,
    max_tokens: usize,
) -> Result<Vec<(Token, usize, usize)>> {
    let bytes = sql.as_bytes();
    if bytes.contains(&0) {
        return Err(Error::InvalidEncoding {
            message: "invalid byte sequence for encoding \"UTF8\": 0x00".to_owned(),
        });
    }
    let mut i = 0usize;
    let mut out = Vec::new();

    while let Some(&b) = bytes.get(i) {
        if b.is_ascii_whitespace() {
            i = i.saturating_add(1);
            continue;
        }
        // `--` line comment
        if b == b'-' && bytes.get(i.saturating_add(1)) == Some(&b'-') {
            i = i.saturating_add(2);
            while let Some(&c) = bytes.get(i) {
                if c == b'\n' {
                    break;
                }
                i = i.saturating_add(1);
            }
            continue;
        }
        // `/* ... */` block comment (supports standard nested SQL comments).
        if b == b'/' && bytes.get(i.saturating_add(1)) == Some(&b'*') {
            i = i.saturating_add(2);
            let mut depth = 1usize;
            while depth > 0 {
                let Some(&c) = bytes.get(i) else {
                    break;
                };
                if c == b'/' && bytes.get(i.saturating_add(1)) == Some(&b'*') {
                    depth = depth.saturating_add(1);
                    i = i.saturating_add(2);
                } else if c == b'*' && bytes.get(i.saturating_add(1)) == Some(&b'/') {
                    depth = depth.saturating_sub(1);
                    i = i.saturating_add(2);
                } else {
                    i = i.saturating_add(1);
                }
            }
            if depth > 0 {
                return Err(lex_err("unterminated block comment"));
            }
            continue;
        }
        Limit::Tokens.check_at(out.len().saturating_add(1), max_tokens, || {
            "SQL statement".into()
        })?;
        let tok_start = i;
        let tok = match b {
            b'(' => {
                i = i.saturating_add(1);
                Token::LParen
            }
            b')' => {
                i = i.saturating_add(1);
                Token::RParen
            }
            b'[' => {
                i = i.saturating_add(1);
                Token::LBracket
            }
            b']' => {
                i = i.saturating_add(1);
                Token::RBracket
            }
            b',' => {
                i = i.saturating_add(1);
                Token::Comma
            }
            b'.' => {
                if bytes
                    .get(i.saturating_add(1))
                    .is_some_and(u8::is_ascii_digit)
                {
                    lex_number(sql, bytes, &mut i)?
                } else {
                    i = i.saturating_add(1);
                    Token::Dot
                }
            }
            b';' => {
                i = i.saturating_add(1);
                Token::Semicolon
            }
            b'*' => {
                i = i.saturating_add(1);
                Token::Star
            }
            b'+' => {
                i = i.saturating_add(1);
                Token::Plus
            }
            b'-' => {
                if bytes.get(i.saturating_add(1)) == Some(&b'>') {
                    if bytes.get(i.saturating_add(2)) == Some(&b'>') {
                        i = i.saturating_add(3);
                        Token::ArrowText
                    } else {
                        i = i.saturating_add(2);
                        Token::Arrow
                    }
                } else {
                    i = i.saturating_add(1);
                    Token::Minus
                }
            }
            b':' if bytes.get(i.saturating_add(1)) == Some(&b':') => {
                i = i.saturating_add(2);
                Token::DoubleColon
            }
            b'/' => {
                i = i.saturating_add(1);
                Token::Slash
            }
            b'%' => {
                i = i.saturating_add(1);
                Token::Percent
            }
            b'&' => {
                i = i.saturating_add(1);
                Token::Amp
            }
            b'|' => {
                if bytes.get(i.saturating_add(1)) == Some(&b'|') {
                    i = i.saturating_add(2);
                    Token::Concat
                } else {
                    i = i.saturating_add(1);
                    Token::Pipe
                }
            }
            b'=' => {
                i = i.saturating_add(1);
                Token::Eq
            }
            b'#' => {
                if bytes.get(i.saturating_add(1)) == Some(&b'>') {
                    if bytes.get(i.saturating_add(2)) == Some(&b'>') {
                        i = i.saturating_add(3);
                        Token::HashArrowText
                    } else {
                        i = i.saturating_add(2);
                        Token::HashArrow
                    }
                } else if bytes.get(i.saturating_add(1)) == Some(&b'-') {
                    i = i.saturating_add(2);
                    Token::HashMinus
                } else {
                    i = i.saturating_add(1);
                    Token::Hash
                }
            }
            b'@' if bytes.get(i.saturating_add(1)) == Some(&b'>') => {
                i = i.saturating_add(2);
                Token::AtGt
            }
            b'?' => {
                if bytes.get(i.saturating_add(1)) == Some(&b'|') {
                    i = i.saturating_add(2);
                    Token::QuestionPipe
                } else if bytes.get(i.saturating_add(1)) == Some(&b'&') {
                    i = i.saturating_add(2);
                    Token::QuestionAmp
                } else {
                    i = i.saturating_add(1);
                    Token::Question
                }
            }
            b'<' => {
                if bytes.get(i.saturating_add(1)) == Some(&b'=') {
                    i = i.saturating_add(2);
                    Token::Le
                } else if bytes.get(i.saturating_add(1)) == Some(&b'>') {
                    i = i.saturating_add(2);
                    Token::Ne
                } else if bytes.get(i.saturating_add(1)) == Some(&b'@') {
                    i = i.saturating_add(2);
                    Token::LtAt
                } else if bytes.get(i.saturating_add(1)) == Some(&b'<') {
                    i = i.saturating_add(2);
                    Token::Shl
                } else {
                    i = i.saturating_add(1);
                    Token::Lt
                }
            }
            b'>' => {
                if bytes.get(i.saturating_add(1)) == Some(&b'=') {
                    i = i.saturating_add(2);
                    Token::Ge
                } else if bytes.get(i.saturating_add(1)) == Some(&b'>') {
                    i = i.saturating_add(2);
                    Token::Shr
                } else {
                    i = i.saturating_add(1);
                    Token::Gt
                }
            }
            b'~' => {
                if bytes.get(i.saturating_add(1)) == Some(&b'*') {
                    i = i.saturating_add(2);
                    Token::TildeStar
                } else {
                    i = i.saturating_add(1);
                    Token::Tilde
                }
            }
            b'!' if bytes.get(i.saturating_add(1)) == Some(&b'=') => {
                i = i.saturating_add(2);
                Token::Ne
            }
            b'!' if bytes.get(i.saturating_add(1)) == Some(&b'~') => {
                if bytes.get(i.saturating_add(2)) == Some(&b'*') {
                    i = i.saturating_add(3);
                    Token::NotTildeStar
                } else {
                    i = i.saturating_add(2);
                    Token::NotTilde
                }
            }
            b'\'' => {
                i = i.saturating_add(1);
                let mut s = String::new();
                let mut closed = false;
                while let Some(&c) = bytes.get(i) {
                    if c == b'\'' {
                        if bytes.get(i.saturating_add(1)) == Some(&b'\'') {
                            s.push('\'');
                            i = i.saturating_add(2);
                        } else {
                            i = i.saturating_add(1);
                            closed = true;
                            break;
                        }
                    } else {
                        let ch = next_char_at(sql, i)?;
                        s.push(ch);
                        i = i.saturating_add(ch.len_utf8());
                    }
                }
                if !closed {
                    return Err(lex_err("unterminated string literal"));
                }
                Token::Str(s)
            }
            b'"' => {
                i = i.saturating_add(1);
                let mut s = String::new();
                let mut closed = false;
                while let Some(&c) = bytes.get(i) {
                    if c == b'"' {
                        if bytes.get(i.saturating_add(1)) == Some(&b'"') {
                            Limit::IdentBytes
                                .check(s.len().saturating_add(1), || "identifier".into())?;
                            s.push('"');
                            i = i.saturating_add(2);
                        } else {
                            i = i.saturating_add(1);
                            closed = true;
                            break;
                        }
                    } else {
                        let ch = next_char_at(sql, i)?;
                        Limit::IdentBytes.check(s.len().saturating_add(ch.len_utf8()), || {
                            "identifier".into()
                        })?;
                        s.push(ch);
                        i = i.saturating_add(ch.len_utf8());
                    }
                }
                if !closed {
                    return Err(lex_err("unterminated quoted identifier"));
                }
                Token::QuotedIdent(s)
            }
            b'0'..=b'9' => lex_number(sql, bytes, &mut i)?,
            b'e' | b'E' if bytes.get(i.saturating_add(1)) == Some(&b'\'') => {
                lex_escape_string(sql, bytes, &mut i)?
            }
            b'a'..=b'z' | b'A'..=b'Z' | b'_' => {
                let start = i;
                while let Some(&c) = bytes.get(i) {
                    if c.is_ascii_alphanumeric() || c == b'_' {
                        i = i.saturating_add(1);
                    } else {
                        break;
                    }
                }
                Limit::IdentBytes.check(i.saturating_sub(start), || "identifier".into())?;
                Token::Ident(str_slice(sql, start, i)?.to_owned())
            }
            b'$' => {
                if let Some(tag_end) = crate::scanner::match_dollar_tag(bytes, i) {
                    let tag_name_len = tag_end.saturating_sub(i).saturating_sub(2);
                    Limit::IdentBytes.check(tag_name_len, || "dollar-quote tag".into())?;
                    let tag = bytes
                        .get(i..tag_end)
                        .ok_or_else(|| lex_err("unterminated dollar-quoted string"))?;
                    let content_start = tag_end;
                    i = tag_end;
                    let mut closed_at = None;
                    while let Some(end) = i.checked_add(tag.len()) {
                        let Some(window) = bytes.get(i..end) else {
                            break;
                        };
                        if window == tag {
                            closed_at = Some(i);
                            i = end;
                            break;
                        }
                        i = i.saturating_add(1);
                    }
                    let Some(content_end) = closed_at else {
                        return Err(lex_err("unterminated dollar-quoted string"));
                    };
                    let content = str_slice(sql, content_start, content_end)?;
                    if content.as_bytes().contains(&0) {
                        return Err(Error::InvalidEncoding {
                            message: "invalid byte sequence for encoding \"UTF8\": 0x00".to_owned(),
                        });
                    }
                    Token::Str(content.to_owned())
                } else {
                    i = i.saturating_add(1);
                    let start = i;
                    while let Some(&c) = bytes.get(i) {
                        if c.is_ascii_digit() {
                            i = i.saturating_add(1);
                        } else {
                            break;
                        }
                    }
                    if i == start {
                        return Err(lex_err("expected parameter index after '$'"));
                    }
                    let idx: usize = str_slice(sql, start, i)?
                        .parse()
                        .map_err(|_| lex_err("invalid parameter index"))?;
                    if idx == 0 {
                        return Err(lex_err("parameter indices are 1-based (got $0)"));
                    }
                    Limit::ParamIndex.check(idx, || format!("parameter index ${idx}"))?;
                    Token::Param(idx)
                }
            }
            _ => {
                let ch = next_char_at(sql, i)?;
                return Err(lex_err(format!("unexpected character {ch:?}")));
            }
        };
        out.push((tok, tok_start, i));
    }

    Ok(out)
}

fn scan_digits_with_sep(
    bytes: &[u8],
    i: &mut usize,
    is_digit: fn(u8) -> bool,
    out: &mut String,
) -> Result<usize> {
    let mut count = 0usize;
    while let Some(&c) = bytes.get(*i) {
        if is_digit(c) {
            out.push(c as char);
            *i = i.saturating_add(1);
            count = count.saturating_add(1);
        } else if c == b'_' {
            if count > 0 && bytes.get(i.saturating_add(1)).is_some_and(|&d| is_digit(d)) {
                *i = i.saturating_add(1);
            } else {
                return Err(lex_err("trailing junk after numeric literal"));
            }
        } else {
            break;
        }
    }
    Ok(count)
}

fn lex_number(sql: &str, bytes: &[u8], i: &mut usize) -> Result<Token> {
    let _ = sql;
    // PostgreSQL 16+ radix integer literals (`0x`/`0o`/`0b`, optional `_` separators).
    if bytes.get(*i) == Some(&b'0')
        && let Some(&prefix @ (b'x' | b'X' | b'o' | b'O' | b'b' | b'B')) =
            bytes.get(i.saturating_add(1))
    {
        let (radix, label, is_digit): (u32, &str, fn(u8) -> bool) = match prefix {
            b'x' | b'X' => (16, "hexadecimal", |c| c.is_ascii_hexdigit()),
            b'o' | b'O' => (8, "octal", |c| matches!(c, b'0'..=b'7')),
            _ => (2, "binary", |c| matches!(c, b'0' | b'1')),
        };
        *i = i.saturating_add(2);
        if bytes.get(*i) == Some(&b'_')
            && bytes.get(i.saturating_add(1)).is_some_and(|&c| is_digit(c))
        {
            *i = i.saturating_add(1);
        }
        let mut digits = String::new();
        let count = scan_digits_with_sep(bytes, i, is_digit, &mut digits)?;
        if count == 0 {
            return Err(lex_err(format!("invalid {label} integer")));
        }
        if bytes
            .get(*i)
            .is_some_and(|&c| c.is_ascii_alphanumeric() || c == b'_')
        {
            return Err(lex_err("trailing junk after numeric literal"));
        }
        return match u64::from_str_radix(&digits, radix) {
            Ok(n) => Ok(Token::Int(n)),
            Err(_) => match u128::from_str_radix(&digits, radix) {
                Ok(n) => Ok(Token::Decimal(n.to_string())),
                Err(_) => Err(lex_err(format!("{label} integer literal out of range"))),
            },
        };
    }

    let mut clean = String::new();
    let mut has_dot = false;
    let mut has_exp = false;
    if bytes.get(*i) == Some(&b'.') {
        // Leading-dot decimal literal (`.5`, `.5e2`): normalize to `0.<frac>` for numeric parsing.
        has_dot = true;
        clean.push_str("0.");
        *i = i.saturating_add(1);
        let _ = scan_digits_with_sep(bytes, i, |c| c.is_ascii_digit(), &mut clean)?;
    } else {
        let _ = scan_digits_with_sep(bytes, i, |c| c.is_ascii_digit(), &mut clean)?;
        if bytes.get(*i) == Some(&b'.') && bytes.get(i.saturating_add(1)) != Some(&b'.') {
            has_dot = true;
            *i = i.saturating_add(1);
            if bytes.get(*i).is_some_and(u8::is_ascii_digit) {
                clean.push('.');
                let _ = scan_digits_with_sep(bytes, i, |c| c.is_ascii_digit(), &mut clean)?;
            }
        }
    }
    if matches!(bytes.get(*i), Some(b'e' | b'E')) {
        has_exp = true;
        clean.push('e');
        *i = i.saturating_add(1);
        if let Some(&sign @ (b'+' | b'-')) = bytes.get(*i) {
            clean.push(sign as char);
            *i = i.saturating_add(1);
        }
        let exp_digits = scan_digits_with_sep(bytes, i, |c| c.is_ascii_digit(), &mut clean)?;
        if exp_digits == 0 {
            return Err(lex_err("invalid float exponent"));
        }
    }
    if bytes
        .get(*i)
        .is_some_and(|&c| c.is_ascii_alphanumeric() || c == b'_')
    {
        return Err(lex_err("trailing junk after numeric literal"));
    }
    if has_exp {
        if rizzdb_core::Value::parse_decimal_untyped(&clean).is_ok() {
            Ok(Token::Decimal(clean))
        } else {
            let f: f64 = clean
                .parse()
                .map_err(|_| lex_err(format!("invalid float literal {clean:?}")))?;
            if !f.is_finite() {
                return Err(lex_err(format!("float literal {clean:?} out of range")));
            }
            Ok(Token::Float(f))
        }
    } else if has_dot {
        Ok(Token::Decimal(clean))
    } else {
        match clean.parse::<u64>() {
            Ok(n) => Ok(Token::Int(n)),
            Err(_) => Ok(Token::Decimal(clean)),
        }
    }
}

fn lex_escape_string(sql: &str, bytes: &[u8], i: &mut usize) -> Result<Token> {
    *i = i.saturating_add(2); // consume `E'` / `e'`
    let mut s = String::new();
    let mut closed = false;
    while let Some(&b) = bytes.get(*i) {
        match b {
            b'\'' => {
                if bytes.get(i.saturating_add(1)) == Some(&b'\'') {
                    s.push('\'');
                    *i = i.saturating_add(2);
                } else {
                    *i = i.saturating_add(1);
                    closed = true;
                    break;
                }
            }
            b'\\' => {
                *i = i.saturating_add(1);
                let Some(&esc) = bytes.get(*i) else {
                    return Err(lex_err("unterminated escape string literal"));
                };
                match esc {
                    b'b' => {
                        s.push('\u{0008}');
                        *i = i.saturating_add(1);
                    }
                    b'f' => {
                        s.push('\u{000C}');
                        *i = i.saturating_add(1);
                    }
                    b'n' => {
                        s.push('\n');
                        *i = i.saturating_add(1);
                    }
                    b'r' => {
                        s.push('\r');
                        *i = i.saturating_add(1);
                    }
                    b't' => {
                        s.push('\t');
                        *i = i.saturating_add(1);
                    }
                    b'\\' => {
                        s.push('\\');
                        *i = i.saturating_add(1);
                    }
                    b'\'' => {
                        s.push('\'');
                        *i = i.saturating_add(1);
                    }
                    b'x' => {
                        *i = i.saturating_add(1);
                        let start = *i;
                        while i.saturating_sub(start) < 2
                            && bytes.get(*i).is_some_and(u8::is_ascii_hexdigit)
                        {
                            *i = i.saturating_add(1);
                        }
                        if *i == start {
                            return Err(lex_err("invalid hexadecimal escape in escape string"));
                        }
                        let val = u8::from_str_radix(str_slice(sql, start, *i)?, 16)
                            .map_err(|_| lex_err("invalid hexadecimal escape in escape string"))?;
                        if val == 0 || val >= 0x80 {
                            return Err(lex_err(
                                "invalid byte sequence for encoding UTF8 in escape string",
                            ));
                        }
                        s.push(val as char);
                    }
                    b'0'..=b'7' => {
                        let start = *i;
                        while i.saturating_sub(start) < 3
                            && bytes.get(*i).is_some_and(|&c| matches!(c, b'0'..=b'7'))
                        {
                            *i = i.saturating_add(1);
                        }
                        let val = u16::from_str_radix(str_slice(sql, start, *i)?, 8)
                            .map_err(|_| lex_err("invalid octal escape in escape string"))?;
                        if val == 0 || val >= 0x80 {
                            return Err(lex_err(
                                "invalid byte sequence for encoding UTF8 in escape string",
                            ));
                        }
                        s.push((val as u8) as char);
                    }
                    b'u' | b'U' => {
                        let want: usize = if esc == b'u' { 4 } else { 8 };
                        *i = i.saturating_add(1);
                        let start = *i;
                        while i.saturating_sub(start) < want
                            && bytes.get(*i).is_some_and(u8::is_ascii_hexdigit)
                        {
                            *i = i.saturating_add(1);
                        }
                        if i.saturating_sub(start) != want {
                            return Err(lex_err("invalid Unicode escape in escape string"));
                        }
                        let code = u32::from_str_radix(str_slice(sql, start, *i)?, 16)
                            .map_err(|_| lex_err("invalid Unicode escape in escape string"))?;
                        if code == 0 {
                            return Err(lex_err("invalid Unicode escape value: \\u0000"));
                        }
                        let ch = char::from_u32(code)
                            .ok_or_else(|| lex_err("invalid Unicode scalar in escape string"))?;
                        s.push(ch);
                    }
                    _ => {
                        let ch = next_char_at(sql, *i)?;
                        s.push(ch);
                        *i = i.saturating_add(ch.len_utf8());
                    }
                }
            }
            _ => {
                let ch = next_char_at(sql, *i)?;
                s.push(ch);
                *i = i.saturating_add(ch.len_utf8());
            }
        }
    }
    if !closed {
        return Err(lex_err("unterminated escape string literal"));
    }
    Ok(Token::Str(s))
}
