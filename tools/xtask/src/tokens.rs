//! Rust sources as tokens. The lexer is `proc-macro2`'s, so comments, string, raw-string and
//! char literals, lifetimes and nested block comments are told apart as rustc tells them, a
//! path or call may span lines, and the input of a macro is seen like any other code. A doc
//! comment arrives as its `#[doc = "..."]` attribute.
//!
//! The tokens of a file are one flat vector; a delimiter's opening token holds the index of
//! its closing one. [`items`] splits a sequence of tokens into items (an item, a field, a
//! match arm, a statement) with their attributes; nothing here knows more Rust grammar than
//! that.

use proc_macro2::{Delimiter, Spacing, TokenStream, TokenTree};
use std::ops::Range;

/// The kind of a token.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Kind {
    /// An identifier or keyword; a raw identifier without its `r#`.
    Ident(String),
    /// One punctuation character.
    Punct(char),
    /// A literal, as written.
    Lit(String),
    /// An opening delimiter and the index of its closing token.
    Open(char, usize),
    /// A closing delimiter.
    Close(char),
}

/// A token with its 1-based line.
#[derive(Debug, Clone)]
pub(crate) struct Tok {
    pub(crate) kind: Kind,
    pub(crate) line: usize,
    /// For punctuation: the next character belongs to the same operator (`::`, `=>`).
    pub(crate) joint: bool,
}

impl Tok {
    /// The identifier, if the token is one.
    pub(crate) fn ident(&self) -> Option<&str> {
        match &self.kind {
            Kind::Ident(s) => Some(s),
            _ => None,
        }
    }

    pub(crate) fn is_ident(&self, name: &str) -> bool {
        self.ident() == Some(name)
    }

    pub(crate) fn is_punct(&self, c: char) -> bool {
        self.kind == Kind::Punct(c)
    }

    /// The index of the closing token, if this one opens `delim`.
    pub(crate) fn opens(&self, delim: char) -> Option<usize> {
        match self.kind {
            Kind::Open(d, close) if d == delim => Some(close),
            _ => None,
        }
    }

    /// The index of the closing token, if this one opens any delimiter.
    pub(crate) fn close(&self) -> Option<usize> {
        match self.kind {
            Kind::Open(_, close) => Some(close),
            _ => None,
        }
    }
}

/// Lexes `text`. Fails if it is not a sequence of Rust tokens with balanced delimiters.
pub(crate) fn lex(text: &str) -> Result<Vec<Tok>, String> {
    let stream: TokenStream = text.parse().map_err(|e| format!("not Rust tokens: {e}"))?;
    let mut out = Vec::new();
    flatten(stream, &mut out);
    Ok(out)
}

fn flatten(stream: TokenStream, out: &mut Vec<Tok>) {
    for tree in stream {
        match tree {
            TokenTree::Ident(i) => {
                let name = i.to_string();
                let name = name.strip_prefix("r#").unwrap_or(&name).to_owned();
                out.push(Tok {
                    kind: Kind::Ident(name),
                    line: i.span().start().line,
                    joint: false,
                });
            }
            TokenTree::Punct(p) => out.push(Tok {
                kind: Kind::Punct(p.as_char()),
                line: p.span().start().line,
                joint: p.spacing() == Spacing::Joint,
            }),
            TokenTree::Literal(l) => out.push(Tok {
                kind: Kind::Lit(l.to_string()),
                line: l.span().start().line,
                joint: false,
            }),
            TokenTree::Group(g) => {
                let (open, close) = match g.delimiter() {
                    Delimiter::Parenthesis => ('(', ')'),
                    Delimiter::Bracket => ('[', ']'),
                    Delimiter::Brace => ('{', '}'),
                    Delimiter::None => (' ', ' '),
                };
                let at = out.len();
                out.push(Tok {
                    kind: Kind::Open(open, 0),
                    line: g.span_open().start().line,
                    joint: false,
                });
                flatten(g.stream(), out);
                out[at].kind = Kind::Open(open, out.len());
                out.push(Tok {
                    kind: Kind::Close(close),
                    line: g.span_close().start().line,
                    joint: false,
                });
            }
        }
    }
}

/// Whether `toks[i]` and `toks[i + 1]` are `::`.
pub(crate) fn path_sep(toks: &[Tok], i: usize) -> bool {
    i + 1 < toks.len() && toks[i].is_punct(':') && toks[i].joint && toks[i + 1].is_punct(':')
}

/// The indexes of the tokens directly in `range` (a group counts as its opening token; its
/// contents are skipped).
pub(crate) fn direct(toks: &[Tok], range: Range<usize>) -> Vec<usize> {
    let mut out = Vec::new();
    let mut i = range.start;
    while i < range.end {
        out.push(i);
        i = toks[i].close().unwrap_or(i) + 1;
    }
    out
}

/// One item of a token sequence: an item proper, a field, a variant, a match arm or a
/// statement, with the outer attributes written before it.
#[derive(Debug, Clone)]
pub(crate) struct Item {
    /// The contents of each outer attribute (the tokens between `#[` and `]`).
    pub(crate) attrs: Vec<Range<usize>>,
    /// The item's own tokens, its terminator included; empty when attributes end a sequence.
    pub(crate) body: Range<usize>,
}

/// What ends an item.
#[derive(PartialEq)]
enum End {
    /// `fn`, `impl`, `struct`, `enum`, `trait`, `mod`, `union`, `macro_rules`: its first brace
    /// group, or `;`. A comma does not end it (generic parameters hold commas).
    BraceOrSemi,
    /// `type`, `use`, `static`, `const`, `let`: `;`.
    Semi,
    /// A field, a variant, a match arm, an expression: `,`, `;`, or its first brace group.
    Any,
}

/// Splits the tokens directly in `range` into items. Inner attributes (`#![...]`) belong to no
/// item and are skipped.
pub(crate) fn items(toks: &[Tok], range: Range<usize>) -> Vec<Item> {
    let mut out = Vec::new();
    let mut i = range.start;
    while i < range.end {
        let mut attrs = Vec::new();
        loop {
            if i + 1 < range.end && toks[i].is_punct('#') {
                if let Some(close) = toks[i + 1].opens('[') {
                    attrs.push(i + 2..close);
                    i = close + 1;
                    continue;
                }
                if i + 2 < range.end
                    && toks[i + 1].is_punct('!')
                    && let Some(close) = toks[i + 2].opens('[')
                {
                    i = close + 1;
                    continue;
                }
            }
            break;
        }
        let start = i;
        let end = end_of(toks, start, range.end);
        let mut j = start;
        while j < range.end {
            let t = &toks[j];
            if let Some(close) = t.close() {
                j = close + 1;
                if t.opens('{').is_some() && end != End::Semi {
                    break;
                }
                continue;
            }
            j += 1;
            if t.is_punct(';') || (t.is_punct(',') && end == End::Any) {
                break;
            }
            // A new attribute starts a new item where the grammar has no terminator (a
            // parameter list has commas, but an attribute on an expression has none before).
            if j < range.end
                && toks[j].is_punct('#')
                && j + 1 < range.end
                && toks[j + 1].opens('[').is_some()
                && end == End::Any
            {
                break;
            }
        }
        if !attrs.is_empty() || j > start {
            out.push(Item {
                attrs,
                body: start..j,
            });
        }
        i = j;
    }
    out
}

/// The terminator of the item whose first token is `toks[start]`.
fn end_of(toks: &[Tok], start: usize, limit: usize) -> End {
    let mut j = start;
    if j < limit && toks[j].is_ident("pub") {
        j += 1;
        if j < limit
            && let Some(close) = toks[j].opens('(')
        {
            j = close + 1;
        }
    }
    loop {
        let Some(word) = toks.get(j).filter(|_| j < limit).and_then(Tok::ident) else {
            return End::Any;
        };
        match word {
            "default" | "async" | "unsafe" => j += 1,
            "extern" => {
                j += 1;
                if j < limit && matches!(toks[j].kind, Kind::Lit(_)) {
                    j += 1;
                }
            }
            "const" => {
                let next = toks
                    .get(j + 1)
                    .filter(|_| j + 1 < limit)
                    .and_then(Tok::ident);
                if matches!(next, Some("fn" | "async" | "unsafe" | "extern")) {
                    j += 1;
                } else {
                    return End::Semi;
                }
            }
            "fn" | "impl" | "struct" | "enum" | "trait" | "mod" | "union" | "macro_rules" => {
                return End::BraceOrSemi;
            }
            "type" | "use" | "static" | "let" => return End::Semi,
            _ => return End::Any,
        }
    }
}

/// The keyword of an item and the name after it (`fn name`, `mod name`, `struct name`), found
/// after its visibility and qualifiers; `None` if the item is not introduced by `keyword`.
pub(crate) fn named<'a>(toks: &'a [Tok], item: &Item, keyword: &str) -> Option<(&'a str, usize)> {
    let mut j = item.body.start;
    if j < item.body.end && toks[j].is_ident("pub") {
        j += 1;
        if j < item.body.end
            && let Some(close) = toks[j].opens('(')
        {
            j = close + 1;
        }
    }
    while j < item.body.end {
        let word = toks[j].ident()?;
        if word == keyword {
            let name = toks.get(j + 1).filter(|_| j + 1 < item.body.end)?.ident()?;
            return Some((name, j + 1));
        }
        match word {
            "default" | "async" | "unsafe" | "const" => j += 1,
            "extern" => {
                j += 1;
                if j < item.body.end && matches!(toks[j].kind, Kind::Lit(_)) {
                    j += 1;
                }
            }
            _ => return None,
        }
    }
    None
}

/// If the attribute is `name(...)`, the range of what is between the parentheses.
pub(crate) fn attr_args(toks: &[Tok], attr: &Range<usize>, name: &str) -> Option<Range<usize>> {
    if attr.len() < 2 || !toks[attr.start].is_ident(name) {
        return None;
    }
    let close = toks[attr.start + 1].opens('(')?;
    (close + 1 == attr.end).then_some(attr.start + 2..close)
}

/// Whether `range` holds `feature = "name"` at any depth.
pub(crate) fn has_feature(toks: &[Tok], range: Range<usize>, name: &str) -> bool {
    let lit = format!("\"{name}\"");
    range.clone().any(|i| {
        i + 2 < range.end
            && toks[i].is_ident("feature")
            && toks[i + 1].is_punct('=')
            && toks[i + 2].kind == Kind::Lit(lit.clone())
    })
}

/// Whether a `cfg` predicate (the tokens in `range`) names `word` outside every `not(...)`.
pub(crate) fn names_outside_not(toks: &[Tok], range: Range<usize>, word: &str) -> bool {
    let mut i = range.start;
    while i < range.end {
        let t = &toks[i];
        if t.is_ident("not")
            && i + 1 < range.end
            && let Some(close) = toks[i + 1].opens('(')
        {
            i = close + 1;
            continue;
        }
        if t.is_ident(word) {
            return true;
        }
        i += 1;
    }
    false
}

/// Whether the item is compiled only for tests or offline formal verification: one of its
/// attributes is `cfg(test)`, `cfg(kani)`, or `cfg(all(..., test|kani, ...))` (not `testing`).
pub(crate) fn test_only(toks: &[Tok], item: &Item) -> bool {
    item.attrs.iter().any(|attr| {
        let Some(args) = attr_args(toks, attr, "cfg") else {
            return false;
        };
        let top = direct(toks, args.clone());
        if top.len() == 1 && (toks[top[0]].is_ident("test") || toks[top[0]].is_ident("kani")) {
            return true;
        }
        if top.len() == 2
            && toks[top[0]].is_ident("all")
            && let Some(close) = toks[top[1]].opens('(')
        {
            return direct(toks, top[1] + 1..close)
                .iter()
                .any(|&i| toks[i].is_ident("test") || toks[i].is_ident("kani"));
        }
        false
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bodies(src: &str) -> Vec<String> {
        let toks = lex(src).unwrap();
        items(&toks, 0..toks.len())
            .iter()
            .map(|it| {
                let words: Vec<String> = it
                    .body
                    .clone()
                    .map(|i| match &toks[i].kind {
                        Kind::Ident(s) | Kind::Lit(s) => s.clone(),
                        Kind::Punct(c) | Kind::Open(c, _) | Kind::Close(c) => c.to_string(),
                    })
                    .collect();
                format!("{}:{}", it.attrs.len(), words.join(" "))
            })
            .collect()
    }

    #[test]
    fn items_end_at_their_terminators() {
        assert_eq!(
            bodies("#[a] fn f<A, B>(x: A) -> B { x } use a::{b, c}; #[b] #[c] x: u8, y => 1,"),
            [
                "1:fn f < A , B > ( x : A ) - > B { x }",
                "0:use a : : { b , c } ;",
                "2:x : u8 ,",
                "0:y = > 1 ,"
            ]
        );
        assert_eq!(
            bodies("const fn f() {} const X: [u8; 2] = [1, 2]; pub(crate) struct S;"),
            [
                "0:const fn f ( ) { }",
                "0:const X : [ u8 ; 2 ] = [ 1 , 2 ] ;",
                "0:pub ( crate ) struct S ;"
            ]
        );
    }

    #[test]
    fn inner_attributes_and_trailing_attributes() {
        assert_eq!(
            bodies("#![allow(x)] fn f() {} #[cfg(test)]"),
            ["0:fn f ( ) { }", "1:"]
        );
    }

    #[test]
    fn comments_and_literals_are_not_identifiers() {
        let toks =
            lex("// cancel\n/* a /* b */ cancel */ \"cancel\" r#\"cancel\"# 'c' r#cancel 'a")
                .unwrap();
        let idents: Vec<&str> = toks.iter().filter_map(Tok::ident).collect();
        assert_eq!(idents, ["cancel", "a"]);
        assert_eq!(toks.iter().find(|t| t.is_ident("cancel")).unwrap().line, 2);
    }

    #[test]
    fn test_only_reads_the_predicate() {
        let check = |src: &str| {
            let toks = lex(src).unwrap();
            test_only(&toks, &items(&toks, 0..toks.len())[0])
        };
        assert!(check("#[cfg(test)] fn f() {}"));
        assert!(check(
            "#[doc(hidden)] #[cfg(all(not(loom), test))] fn f() {}"
        ));
        assert!(!check("#[cfg(testing)] fn f() {}"));
        assert!(!check("#[cfg(not(test))] fn f() {}"));
        assert!(!check("#[cfg(any(test, feature = \"testing\"))] fn f() {}"));
        assert!(!check("#[cfg_attr(test, allow(dead_code))] fn f() {}"));
    }
}
