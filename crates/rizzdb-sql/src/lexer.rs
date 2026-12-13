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
        message: msg.into(),
    }
}

/// Hard upper bound on the number of lexical tokens produced from a single SQL statement
/// (~24 MiB transient token vector even without a `QueryMemoryPool`; dynamically tightened by
/// `prepare_sql` whenever a `QueryMemoryPool` is active).
pub const MAX_TOKENS: usize = 524_288;

/// Tokenizes `sql` into a flat token stream with byte spans `(token, start, end)`, capped at
/// [`MAX_TOKENS`].
pub(crate) fn tokenize_spanned(sql: &str) -> Result<Vec<(Token, usize, usize)>> {
    tokenize_spanned_with_limit(sql, MAX_TOKENS)
}

/// Tokenizes `sql` into a flat token stream with byte spans `(token, start, end)`, rejecting any
/// statement that exceeds `max_tokens` tokens before allocating further token entries.
pub(crate) fn tokenize_spanned_with_limit(
    sql: &str,
    max_tokens: usize,
) -> Result<Vec<(Token, usize, usize)>> {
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
        if out.len() >= max_tokens {
            return Err(lex_err(format!(
                "SQL statement exceeds maximum token limit ({max_tokens})"
            )));
        }
        let tok_start = i;
        let tok = match b {
            b'(' => {
                i += 1;
                Token::LParen
            }
            b')' => {
                i += 1;
                Token::RParen
            }
            b'[' => {
                i += 1;
                Token::LBracket
            }
            b']' => {
                i += 1;
                Token::RBracket
            }
            b',' => {
                i += 1;
                Token::Comma
            }
            b'.' => {
                i += 1;
                Token::Dot
            }
            b';' => {
                i += 1;
                Token::Semicolon
            }
            b'*' => {
                i += 1;
                Token::Star
            }
            b'+' => {
                i += 1;
                Token::Plus
            }
            b'-' => {
                if bytes.get(i + 1) == Some(&b'>') {
                    if bytes.get(i + 2) == Some(&b'>') {
                        i += 3;
                        Token::ArrowText
                    } else {
                        i += 2;
                        Token::Arrow
                    }
                } else {
                    i += 1;
                    Token::Minus
                }
            }
            b':' if bytes.get(i + 1) == Some(&b':') => {
                i += 2;
                Token::DoubleColon
            }
            b'/' => {
                i += 1;
                Token::Slash
            }
            b'%' => {
                i += 1;
                Token::Percent
            }
            b'|' if bytes.get(i + 1) == Some(&b'|') => {
                i += 2;
                Token::Concat
            }
            b'=' => {
                i += 1;
                Token::Eq
            }
            b'<' => {
                if bytes.get(i + 1) == Some(&b'=') {
                    i += 2;
                    Token::Le
                } else if bytes.get(i + 1) == Some(&b'>') {
                    i += 2;
                    Token::Ne
                } else {
                    i += 1;
                    Token::Lt
                }
            }
            b'>' => {
                if bytes.get(i + 1) == Some(&b'=') {
                    i += 2;
                    Token::Ge
                } else {
                    i += 1;
                    Token::Gt
                }
            }
            b'~' => {
                if bytes.get(i + 1) == Some(&b'*') {
                    i += 2;
                    Token::TildeStar
                } else {
                    i += 1;
                    Token::Tilde
                }
            }
            b'!' if bytes.get(i + 1) == Some(&b'=') => {
                i += 2;
                Token::Ne
            }
            b'!' if bytes.get(i + 1) == Some(&b'~') => {
                if bytes.get(i + 2) == Some(&b'*') {
                    i += 3;
                    Token::NotTildeStar
                } else {
                    i += 2;
                    Token::NotTilde
                }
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
                Token::Str(s)
            }
            b'"' => {
                const MAX_IDENT_BYTES: usize = 256;
                i += 1;
                let mut s = String::new();
                let mut closed = false;
                while i < bytes.len() {
                    if bytes[i] == b'"' {
                        if bytes.get(i + 1) == Some(&b'"') {
                            if s.len() >= MAX_IDENT_BYTES {
                                return Err(lex_err(format!(
                                    "identifier exceeds maximum length ({MAX_IDENT_BYTES} bytes)"
                                )));
                            }
                            s.push('"');
                            i += 2;
                        } else {
                            i += 1;
                            closed = true;
                            break;
                        }
                    } else {
                        let ch = sql[i..].chars().next().expect("valid utf8");
                        if s.len().saturating_add(ch.len_utf8()) > MAX_IDENT_BYTES {
                            return Err(lex_err(format!(
                                "identifier exceeds maximum length ({MAX_IDENT_BYTES} bytes)"
                            )));
                        }
                        s.push(ch);
                        i += ch.len_utf8();
                    }
                }
                if !closed {
                    return Err(lex_err("unterminated quoted identifier"));
                }
                Token::QuotedIdent(s)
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
                    if rizzdb_core::Value::parse_decimal_untyped(text).is_ok() {
                        Token::Decimal(text.to_owned())
                    } else {
                        let f: f64 = text
                            .parse()
                            .map_err(|_| lex_err(format!("invalid float literal {text:?}")))?;
                        if !f.is_finite() {
                            return Err(lex_err(format!("float literal {text:?} out of range")));
                        }
                        Token::Float(f)
                    }
                } else if has_dot {
                    Token::Decimal(text.to_owned())
                } else {
                    match text.parse::<u64>() {
                        Ok(n) => Token::Int(n),
                        Err(_) => Token::Decimal(text.to_owned()),
                    }
                }
            }
            b'a'..=b'z' | b'A'..=b'Z' | b'_' => {
                const MAX_IDENT_BYTES: usize = 256;
                let start = i;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                if i - start > MAX_IDENT_BYTES {
                    return Err(lex_err(format!(
                        "identifier exceeds maximum length ({MAX_IDENT_BYTES} bytes)"
                    )));
                }
                Token::Ident(sql[start..i].to_owned())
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
                Token::Param(idx)
            }
            _ => {
                let ch = sql[i..].chars().next().expect("valid utf8");
                return Err(lex_err(format!("unexpected character {ch:?}")));
            }
        };
        out.push((tok, tok_start, i));
    }

    Ok(out)
}
