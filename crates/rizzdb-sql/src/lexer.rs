//! SQL tokenizer.

use rizzdb_core::{Error, Result};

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
    /// `::` (PostgreSQL-style type cast)
    DoubleColon,
    /// `/`
    Slash,
    /// `%`
    Percent,
    /// `||` (string concatenation)
    Concat,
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
    /// Positional parameter placeholder (`$1`, `$2`, ...; 1-based).
    Param(usize),
}

fn lex_err(msg: impl Into<String>) -> Error {
    Error::InvalidQuery {
        message: msg.into(),
    }
}

/// Tokenizes `sql` into a flat token stream (ignoring whitespace, `--` line comments, and
/// `/* ... */` block comments).
pub(crate) fn tokenize(sql: &str) -> Result<Vec<Token>> {
    let bytes = sql.as_bytes();
    let mut i = 0;
    let mut out = Vec::new();

    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        // `--` line comment
        if b == b'-' && bytes.get(i + 1) == Some(&b'-') {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // `/* ... */` block comment (supports standard nested SQL comments).
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            let mut depth = 1usize;
            while i < bytes.len() && depth > 0 {
                if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            if depth > 0 {
                return Err(lex_err("unterminated block comment"));
            }
            continue;
        }
        match b {
            b'(' => {
                out.push(Token::LParen);
                i += 1;
            }
            b')' => {
                out.push(Token::RParen);
                i += 1;
            }
            b',' => {
                out.push(Token::Comma);
                i += 1;
            }
            b'.' => {
                out.push(Token::Dot);
                i += 1;
            }
            b';' => {
                out.push(Token::Semicolon);
                i += 1;
            }
            b'*' => {
                out.push(Token::Star);
                i += 1;
            }
            b'+' => {
                out.push(Token::Plus);
                i += 1;
            }
            b'-' => {
                if bytes.get(i + 1) == Some(&b'>') {
                    if bytes.get(i + 2) == Some(&b'>') {
                        out.push(Token::ArrowText);
                        i += 3;
                    } else {
                        out.push(Token::Arrow);
                        i += 2;
                    }
                } else {
                    out.push(Token::Minus);
                    i += 1;
                }
            }
            b':' if bytes.get(i + 1) == Some(&b':') => {
                out.push(Token::DoubleColon);
                i += 2;
            }
            b'/' => {
                out.push(Token::Slash);
                i += 1;
            }
            b'%' => {
                out.push(Token::Percent);
                i += 1;
            }
            b'|' if bytes.get(i + 1) == Some(&b'|') => {
                out.push(Token::Concat);
                i += 2;
            }
            b'=' => {
                out.push(Token::Eq);
                i += 1;
            }
            b'<' => {
                if bytes.get(i + 1) == Some(&b'=') {
                    out.push(Token::Le);
                    i += 2;
                } else if bytes.get(i + 1) == Some(&b'>') {
                    out.push(Token::Ne);
                    i += 2;
                } else {
                    out.push(Token::Lt);
                    i += 1;
                }
            }
            b'>' => {
                if bytes.get(i + 1) == Some(&b'=') {
                    out.push(Token::Ge);
                    i += 2;
                } else {
                    out.push(Token::Gt);
                    i += 1;
                }
            }
            b'!' if bytes.get(i + 1) == Some(&b'=') => {
                out.push(Token::Ne);
                i += 2;
            }
            b'\'' => {
                i += 1;
                let mut s = String::new();
                let mut closed = false;
                while i < bytes.len() {
                    if bytes[i] == b'\'' {
                        if bytes.get(i + 1) == Some(&b'\'') {
                            s.push('\'');
                            i += 2;
                        } else {
                            i += 1;
                            closed = true;
                            break;
                        }
                    } else {
                        let ch = sql[i..].chars().next().expect("valid utf8");
                        s.push(ch);
                        i += ch.len_utf8();
                    }
                }
                if !closed {
                    return Err(lex_err("unterminated string literal"));
                }
                out.push(Token::Str(s));
            }
            b'"' => {
                i += 1;
                let mut s = String::new();
                let mut closed = false;
                while i < bytes.len() {
                    if bytes[i] == b'"' {
                        if bytes.get(i + 1) == Some(&b'"') {
                            s.push('"');
                            i += 2;
                        } else {
                            i += 1;
                            closed = true;
                            break;
                        }
                    } else {
                        let ch = sql[i..].chars().next().expect("valid utf8");
                        s.push(ch);
                        i += ch.len_utf8();
                    }
                }
                if !closed {
                    return Err(lex_err("unterminated quoted identifier"));
                }
                out.push(Token::QuotedIdent(s));
            }
            b'0'..=b'9' => {
                let start = i;
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
                let mut has_dot = false;
                let mut has_exp = false;
                if bytes.get(i) == Some(&b'.') && bytes.get(i + 1).is_some_and(u8::is_ascii_digit) {
                    has_dot = true;
                    i += 1;
                    while i < bytes.len() && bytes[i].is_ascii_digit() {
                        i += 1;
                    }
                }
                if matches!(bytes.get(i), Some(b'e' | b'E')) {
                    has_exp = true;
                    i += 1;
                    if matches!(bytes.get(i), Some(b'+' | b'-')) {
                        i += 1;
                    }
                    let exp_start = i;
                    while i < bytes.len() && bytes[i].is_ascii_digit() {
                        i += 1;
                    }
                    if i == exp_start {
                        return Err(lex_err("invalid float exponent"));
                    }
                }
                let text = &sql[start..i];
                if has_exp {
                    let f: f64 = text
                        .parse()
                        .map_err(|_| lex_err(format!("invalid float literal {text:?}")))?;
                    if !f.is_finite() {
                        return Err(lex_err(format!("float literal {text:?} out of range")));
                    }
                    out.push(Token::Float(f));
                } else if has_dot {
                    out.push(Token::Decimal(text.to_owned()));
                } else {
                    let n: u64 = text
                        .parse()
                        .map_err(|_| lex_err(format!("invalid integer literal {text:?}")))?;
                    out.push(Token::Int(n));
                }
            }
            b'a'..=b'z' | b'A'..=b'Z' | b'_' => {
                let start = i;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                out.push(Token::Ident(sql[start..i].to_owned()));
            }
            b'$' => {
                i += 1;
                let start = i;
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
                if i == start {
                    return Err(lex_err("expected parameter index after '$'"));
                }
                let idx: usize = sql[start..i]
                    .parse()
                    .map_err(|_| lex_err("invalid parameter index"))?;
                if idx == 0 {
                    return Err(lex_err("parameter indices are 1-based (got $0)"));
                }
                const MAX_PARAM_INDEX: usize = 32_767;
                if idx > MAX_PARAM_INDEX {
                    return Err(lex_err(format!(
                        "parameter index ${idx} exceeds maximum ({MAX_PARAM_INDEX})"
                    )));
                }
                out.push(Token::Param(idx));
            }
            _ => {
                let ch = sql[i..].chars().next().expect("valid utf8");
                return Err(lex_err(format!("unexpected character {ch:?}")));
            }
        }
    }

    Ok(out)
}
