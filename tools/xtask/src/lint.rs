//! `cargo xtask check-disallowed`: the source lints of the repository.
//!
//! Each rule keeps an invariant that the compiler does not (a decision of an ADR or a phase
//! spec, named at the rule). A rule that reads Rust reads tokens ([`crate::tokens`]), so
//! comments and literals are not code, a path or a call may span lines, and the input of a
//! macro is checked like other code. The rules that forbid a word everywhere, comments
//! included, read lines.
//!
//! Every rule has a fixture under `tests/fixtures/`; a run first proves on it that the rule
//! fires: the rule must report exactly the fixture's lines marked `// VIOLATION:`.

use crate::tokens::{
    Item, Kind, Tok, attr_args, direct, has_feature, items, lex, named, path_sep, test_only,
};
use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;

type Res<T> = Result<T, String>;
/// A rule: the lines of a file it reports.
type Rule<'a> = &'a dyn Fn(&Source) -> BTreeSet<usize>;

/// A file read for a rule.
pub(crate) struct Source {
    /// The path as reported: relative to the repository root, `/`-separated.
    pub(crate) rel: String,
    pub(crate) lines: Vec<String>,
    pub(crate) toks: Vec<Tok>,
}

impl Source {
    /// Reads `path` as lines only (for the rules that read text, and files that are not Rust).
    fn text(root: &Path, path: &Path) -> Res<Self> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("cannot read {}: {e}", rel(root, path)))?;
        Ok(Self::from_text(&rel(root, path), &text))
    }

    fn from_text(rel: &str, text: &str) -> Self {
        Self {
            rel: rel.to_owned(),
            lines: text.lines().map(str::to_owned).collect(),
            toks: Vec::new(),
        }
    }

    /// Reads and lexes `path`.
    fn rust(root: &Path, path: &Path) -> Res<Self> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("cannot read {}: {e}", rel(root, path)))?;
        Self::from_rust(&rel(root, path), &text)
    }

    pub(crate) fn from_rust(rel: &str, text: &str) -> Res<Self> {
        let mut src = Self::from_text(rel, text);
        src.toks = lex(text).map_err(|e| format!("{rel}: {e}"))?;
        Ok(src)
    }

    fn all(&self) -> Range<usize> {
        0..self.toks.len()
    }

    /// The report line of a 1-based source line.
    fn report(&self, line: usize) -> String {
        format!(
            "{}:{}: {}",
            self.rel,
            line,
            self.lines.get(line - 1).map_or("", String::as_str)
        )
    }
}

fn rel(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

fn ident_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// Whether `line` holds `word` with no `extra` character and no identifier character directly
/// before or after it.
fn has_word(line: &str, word: &str, extra: &str) -> bool {
    let boundary = |c: Option<char>| c.is_none_or(|c| !ident_char(c) && !extra.contains(c));
    line.match_indices(word).any(|(at, _)| {
        boundary(line[..at].chars().next_back()) && boundary(line[at + word.len()..].chars().next())
    })
}

/// Visits the items of `range` and, recursively, of every group inside them. `visit` returns
/// `None` to skip an item with everything in it, or the context for the item's groups.
fn walk<C: Clone>(
    toks: &[Tok],
    range: Range<usize>,
    ctx: &C,
    visit: &mut impl FnMut(&Item, &C) -> Option<C>,
) {
    for item in items(toks, range) {
        let Some(inner) = visit(&item, ctx) else {
            continue;
        };
        for i in direct(toks, item.body.clone()) {
            if let Some(close) = toks[i].close() {
                walk(toks, i + 1..close, &inner, visit);
            }
        }
    }
}

/// A line allowed by a marker comment (`// slot:`, `// legacy:`): the marker is on the line
/// itself, or on the line before when that line is not itself a use.
fn marked(src: &Source, line: usize, marker: &str, uses: &BTreeSet<usize>) -> bool {
    let has = |l: usize| {
        src.lines
            .get(l - 1)
            .is_some_and(|text| text.contains(marker))
    };
    has(line) || (line > 1 && has(line - 1) && !uses.contains(&(line - 1)))
}

// --- The rules. Each returns the lines it reports. ---

/// Phase 16 ("Reading paths"): a positional slot read of a row, `.values()[..]`, outside test
/// code, without a `// slot: <why the row has the slot>` marker. Rows stored under older
/// definitions are read through `Row::slot` / `Row::get_or`.
pub(crate) fn slot_reads(src: &Source) -> BTreeSet<usize> {
    let t = &src.toks;
    let mut reads = BTreeSet::new();
    walk(t, src.all(), &(), &mut |item, ()| {
        if test_only(t, item) {
            return None;
        }
        for i in direct(t, item.body.clone()) {
            if i + 4 < t.len()
                && t[i].is_punct('.')
                && t[i + 1].is_ident("values")
                && t[i + 2].opens('(') == Some(i + 3)
                && t[i + 4].opens('[').is_some()
            {
                reads.insert(t[i + 1].line);
            }
        }
        Some(())
    });
    reads
        .iter()
        .copied()
        .filter(|&l| !marked(src, l, "// slot:", &reads))
        .collect()
}

const DISPATCH_ENUMS: [&str; 3] = ["Value", "DataType", "TypeKind"];
const DISPATCH_VARIANTS: [&str; 3] = ["Decimal", "Date", "Timestamp"];
/// The codec's value and data-type tag functions (`rizzdb-log/src/codec.rs`).
pub(crate) const CODEC_FNS: [&str; 6] = [
    "put_value",
    "get_value",
    "skip_value",
    "value_len",
    "put_data_type",
    "get_data_type",
];

/// Phase 22 (exit 4, ADR-0026 decision 3): one type-dispatch point. Outside test code and the
/// functions named in `exempt_fns`, no code names a `Decimal`, `Date` or `Timestamp` variant of
/// `Value`, `DataType` or `TypeKind`: as `Enum::Variant` or `Self::Variant`, through a glob or
/// braced import of the enum's variants, or behind a renaming import or a type alias of the
/// enum (which would hide `T::Date`).
pub(crate) fn dispatch_uses(src: &Source, exempt_fns: &[&str]) -> BTreeSet<usize> {
    let t = &src.toks;
    let is_enum = |i: usize| {
        t.get(i)
            .and_then(Tok::ident)
            .is_some_and(|s| DISPATCH_ENUMS.contains(&s))
    };
    let is_variant = |i: usize| {
        t.get(i)
            .and_then(Tok::ident)
            .is_some_and(|s| DISPATCH_VARIANTS.contains(&s))
    };
    let mut out = BTreeSet::new();
    walk(t, src.all(), &(), &mut |item, ()| {
        if test_only(t, item)
            || named(t, item, "fn").is_some_and(|(name, _)| exempt_fns.contains(&name))
        {
            return None;
        }
        for i in direct(t, item.body.clone()) {
            if (is_enum(i) || t[i].is_ident("Self")) && path_sep(t, i + 1) && is_variant(i + 3) {
                out.insert(t[i + 3].line);
            }
            if is_enum(i) && path_sep(t, i + 1) {
                if t.get(i + 3).is_some_and(|x| x.is_punct('*')) {
                    out.insert(t[i + 3].line);
                }
                if let Some(close) = t.get(i + 3).and_then(|x| x.opens('{')) {
                    out.extend((i + 4..close).filter(|&k| is_variant(k)).map(|k| t[k].line));
                }
            }
            if is_enum(i)
                && t.get(i + 1).is_some_and(|x| x.is_ident("as"))
                && t.get(i + 2).is_some_and(|x| x.ident().is_some())
            {
                out.insert(t[i].line);
            }
            if t[i].is_ident("type")
                && t.get(i + 1).is_some_and(|x| x.ident().is_some())
                && t.get(i + 2).is_some_and(|x| x.is_punct('='))
            {
                let mut j = i + 3;
                if path_sep(t, j) {
                    j += 2;
                }
                while t.get(j).is_some_and(|x| x.ident().is_some()) && path_sep(t, j + 1) {
                    j += 3;
                }
                if is_enum(j) && t.get(j + 1).is_some_and(|x| x.is_punct(';')) {
                    out.insert(t[j].line);
                }
            }
        }
        Some(())
    });
    out
}

/// ADR-0028: the identifier/keyword `unsafe` or `unsafe_code` in Rust tokens (ignoring string/char
/// literals and comments).
pub(crate) fn unsafe_words(src: &Source) -> BTreeSet<usize> {
    src.toks
        .iter()
        .filter(|t| matches!(t.ident(), Some("unsafe" | "unsafe_code")))
        .map(|t| t.line)
        .collect()
}

const LOOM_MODULES: [&str; 3] = ["loom_tests", "loom_flag", "loom_read_guard"];

/// Phase 28 ("Check commands"): the loom command selects its tests by the filter `loom_`.
/// No `fn` or `mod` name contains `loom_` after another character (`bloom_x` would match the
/// filter). A `fn` or `mod` whose name starts with `loom_` is allowed only in a loom file
/// (`loom_tests.rs`, `*_loom.rs`, under `loom_read_guard/`), inside an allowed loom module, or,
/// for a module, as `mod loom_tests`, `mod loom_flag` or `mod loom_read_guard` with a `cfg`
/// naming `loom` and no `not(loom`. A module declared from a loom file (`mod x_loom`, or a
/// `#[path]` to one) carries that cfg as well. A name a macro generates is not seen.
pub(crate) fn loom_names(src: &Source) -> BTreeSet<usize> {
    let t = &src.toks;
    let loom_file = src.rel.ends_with("/loom_tests.rs")
        || src.rel == "loom_tests.rs"
        || src.rel.ends_with("_loom.rs")
        || src.rel.contains("/loom_read_guard/")
        || src.rel.starts_with("loom_read_guard/");
    let mut out = BTreeSet::new();
    walk(t, src.all(), &loom_file, &mut |item, &free| {
        let gated = item.attrs.iter().any(|attr| {
            attr_args(t, attr, "cfg").is_some_and(|args| {
                args.clone().any(|i| t[i].is_ident("loom"))
                    && !args.clone().any(|i| {
                        t[i].is_ident("not")
                            && t[i + 1].opens('(').is_some()
                            && t.get(i + 2).is_some_and(|x| x.is_ident("loom"))
                    })
            })
        });
        let path_loom = item.attrs.iter().any(|attr| {
            attr.len() == 3
                && t[attr.start].is_ident("path")
                && matches!(&t[attr.start + 2].kind, Kind::Lit(s)
                    if s.ends_with("_loom.rs\"") || s.ends_with("loom_tests.rs\""))
        });
        let mut inner = free;
        if let Some((name, at)) = named(t, item, "fn")
            && (name[1..].contains("loom_") || (!free && name.starts_with("loom_")))
        {
            out.insert(t[at].line);
        }
        if let Some((name, at)) = named(t, item, "mod") {
            let allowed = LOOM_MODULES.contains(&name) && gated;
            let mut bad = name[1..].contains("loom_");
            if !free {
                bad |= name.starts_with("loom_") && !allowed;
                bad |= (path_loom || name.ends_with("_loom")) && !gated;
            }
            if bad {
                out.insert(t[at].line);
            }
            inner = free || allowed;
        }
        Some(inner)
    });
    out
}

/// Phase 29a (criterion 6): `Column::raw_parts_mut` named in code outside test code.
pub(crate) fn raw_parts_uses(src: &Source) -> BTreeSet<usize> {
    let t = &src.toks;
    let mut out = BTreeSet::new();
    walk(t, src.all(), &(), &mut |item, ()| {
        if test_only(t, item) {
            return None;
        }
        out.extend(
            direct(t, item.body.clone())
                .into_iter()
                .filter(|&i| t[i].is_ident("raw_parts_mut"))
                .map(|i| t[i].line),
        );
        Some(())
    });
    out
}

/// The `MAX_*` constants of `crates/rizzdb-sql/src/limits.rs`.
const LIMIT_CONSTS: [&str; 9] = [
    "MAX_TOKENS",
    "MAX_EXPR_DEPTH",
    "MAX_TREE_DEPTH",
    "MAX_ARITH_CHAIN",
    "MAX_AST_NODES",
    "MAX_COLUMNS",
    "MAX_TABLE_CONSTRAINTS",
    "MAX_CTES",
    "MAX_JOINS",
];

/// ADR-0066 (query limits): a frontend limit is named outside test code only through
/// `Limit`, so `Limit::check` is the one place it is compared and its error worded.
pub(crate) fn limit_uses(src: &Source) -> BTreeSet<usize> {
    let t = &src.toks;
    let mut out = BTreeSet::new();
    walk(t, src.all(), &(), &mut |item, ()| {
        if test_only(t, item) {
            return None;
        }
        out.extend(
            direct(t, item.body.clone())
                .into_iter()
                .filter(|&i| t[i].ident().is_some_and(|id| LIMIT_CONSTS.contains(&id)))
                .map(|i| t[i].line),
        );
        Some(())
    });
    out
}

/// The `Txn` / `Reader` reads that return a whole key range, index range or id list in one
/// `Vec` or `Batch` (ADR-0067).
/// The execution and storage crates the thread-locals check covers (ADR-0080).
const THREAD_LOCAL_CRATES: [&str; 9] = [
    "rizzdb-core",
    "rizzdb-sql",
    "rizzdb-exec",
    "rizzdb-query",
    "rizzdb-txn",
    "rizzdb-store",
    "rizzdb-lsm",
    "rizzdb-index",
    "rizzdb-log",
];

const WHOLE_READS: [&str; 7] = [
    "scan_range",
    "scan_range_columns",
    "scan_range_keep_columns",
    "index_range_keep_columns",
    "index_read",
    "multi_get",
    "fetch_rows_columns",
];

/// The first line of the statement holding token `i`: the line after the nearest `;`, `{` or `}`
/// before it (a nested block of the statement itself ends the search early, so a marker is
/// never taken from before the statement).
fn statement_start(t: &[Tok], i: usize) -> usize {
    (0..i)
        .rev()
        .find(|&k| t[k].is_punct(';') || t[k].opens('{').is_some() || t[k].kind == Kind::Close('}'))
        .map_or(t[i].line, |k| t[k + 1].line)
}

/// ADR-0067 (row cursors): outside `rizzdb-txn`, a range is read through the streaming
/// cursors (`scan_range_stream`, `index_ranges_stream`); a call of a whole-range read
/// ([`WHOLE_READS`]) outside test code needs a `// whole-read: <why it is bounded>` marker, on
/// its line, the line above it, or anywhere from the line above its statement (rustfmt keeps
/// a comment above a method chain's first line).
pub(crate) fn whole_reads(src: &Source) -> BTreeSet<usize> {
    let t = &src.toks;
    let mut calls = BTreeSet::new();
    let mut starts = std::collections::BTreeMap::new();
    walk(t, src.all(), &(), &mut |item, ()| {
        if test_only(t, item) {
            return None;
        }
        for i in direct(t, item.body.clone()) {
            if i + 2 < t.len()
                && t[i].is_punct('.')
                && t[i + 1].ident().is_some_and(|id| WHOLE_READS.contains(&id))
                && t[i + 2].opens('(').is_some()
            {
                calls.insert(t[i + 1].line);
                starts
                    .entry(t[i + 1].line)
                    .or_insert_with(|| statement_start(t, i));
            }
        }
        Some(())
    });
    let marker = "// whole-read:";
    calls
        .iter()
        .copied()
        .filter(|&l| {
            let start = starts.get(&l).copied().unwrap_or(l);
            let in_statement = (start..l).any(|k| {
                src.lines
                    .get(k - 1)
                    .is_some_and(|text| text.contains(marker))
            });
            !(marked(src, l, marker, &calls) || in_statement || marked(src, start, marker, &calls))
        })
        .collect()
}

/// ADR-0080 (explicit query context): no thread-local carries per-statement state; outside
/// test and `testing` code, a `thread_local!` needs a
/// `// thread-local: <why it holds no per-statement state>` marker.
pub(crate) fn thread_locals(src: &Source) -> BTreeSet<usize> {
    let t = &src.toks;
    let mut uses = BTreeSet::new();
    walk(t, src.all(), &(), &mut |item, ()| {
        if test_only(t, item) || testing_only(t, item) {
            return None;
        }
        for i in direct(t, item.body.clone()) {
            if t[i].is_ident("thread_local") && t.get(i + 1).is_some_and(|x| x.is_punct('!')) {
                uses.insert(t[i].line);
            }
        }
        Some(())
    });
    uses.iter()
        .copied()
        .filter(|&l| !marked(src, l, "// thread-local:", &uses))
        .collect()
}

/// ADR-0068 (one namespace): the FROM clause's scoping rules live in `BindScope`
/// (`crates/rizzdb-sql/src/ir.rs`). Elsewhere, outside test code and without a
/// `// scope: <why>` marker, a read of a join's `.natural` flag is reported unless it is passed
/// to `push_join(..)` or copied into a struct literal (`natural: j.natural`), and so is any use
/// of `natural_shadow`.
pub(crate) fn scope_rules(src: &Source) -> BTreeSet<usize> {
    let t = &src.toks;
    let mut uses = BTreeSet::new();
    let in_push_join = |i: usize| {
        (1..i).rev().any(|k| {
            t[k].opens('(').is_some_and(|close| close > i) && t[k - 1].is_ident("push_join")
        })
    };
    walk(t, src.all(), &(), &mut |item, ()| {
        if test_only(t, item) {
            return None;
        }
        for i in direct(t, item.body.clone()) {
            if t[i].is_ident("natural_shadow") {
                uses.insert(t[i].line);
            }
            let read = i + 1 < t.len()
                && t[i].is_punct('.')
                && t[i + 1].is_ident("natural")
                && t.get(i + 2).is_none_or(|n| n.opens('(').is_none());
            if !read {
                continue;
            }
            let copied = i >= 3
                && t[i - 1].ident().is_some()
                && t[i - 2].is_punct(':')
                && !t[i - 2].joint
                && !t[i - 3].is_punct(':')
                && t[i - 3].is_ident("natural");
            if !copied && !in_push_join(i) {
                uses.insert(t[i + 1].line);
            }
        }
        Some(())
    });
    uses.iter()
        .copied()
        .filter(|&l| !marked(src, l, "// scope:", &uses))
        .collect()
}

const RETIRED_CAST_SHIMS: [&str; 3] = [
    "\"PG_CAST_ARRAY\"",
    "\"PG_CAST_ARRAY_NUMERIC\"",
    "\"PG_CAST_NUMERIC\"",
];

/// Canonical value semantics: outside `crates/rizzdb-core/src` and test code, forbids direct
/// `sql_set_eq` / `sql_set_hash` calls (use `rizzdb_core::SqlSetKey`), retired `PG_CAST_*`
/// function-name shims (use `CastTarget` / `CastRegistry`), and ad-hoc `Value::float(... as f64)`
/// conversions.
pub(crate) fn canonical_semantics(src: &Source) -> BTreeSet<usize> {
    let t = &src.toks;
    let mut out = BTreeSet::new();
    walk(t, src.all(), &(), &mut |item, ()| {
        if test_only(t, item) {
            return None;
        }
        for i in direct(t, item.body.clone()) {
            if matches!(t[i].ident(), Some("sql_set_eq" | "sql_set_hash")) {
                out.insert(t[i].line);
            }
            if matches!(&t[i].kind, Kind::Lit(s) if RETIRED_CAST_SHIMS.contains(&s.as_str())) {
                out.insert(t[i].line);
            }
            if t[i].is_ident("Value")
                && path_sep(t, i + 1)
                && t.get(i + 3).is_some_and(|x| x.is_ident("float"))
                && let Some(close) = t.get(i + 4).and_then(|x| x.opens('('))
                && (i + 5..close)
                    .any(|k| t[k].is_ident("as") && t.get(k + 1).is_some_and(|x| x.is_ident("f64")))
            {
                out.insert(t[i].line);
            }
        }
        Some(())
    });
    out
}

/// Phase 29a (criterion 4a): a line of `cargo tree -e features,no-dev` that names a `testing`
/// or `verify` feature.
pub(crate) fn tree_features(src: &Source) -> BTreeSet<usize> {
    (1..=src.lines.len())
        .filter(|&l| {
            let line = &src.lines[l - 1];
            line.contains("feature \"testing\"") || line.contains("feature \"verify\"")
        })
        .collect()
}

/// Phase 29a (criterion 4b): a `pub` or `pub(crate)` `mod testing` or `struct TestHooks` has
/// the attribute `#[cfg(feature = "testing")]`, exactly; a `pub(crate)` one may have exactly
/// `#[cfg(test)]` instead (a unit-test helper, which no other crate can reach).
pub(crate) fn testing_gates(src: &Source) -> BTreeSet<usize> {
    let t = &src.toks;
    let mut out = BTreeSet::new();
    walk(t, src.all(), &(), &mut |item, ()| {
        let at = match (named(t, item, "mod"), named(t, item, "struct")) {
            (Some(("testing", at)), _) | (_, Some(("TestHooks", at))) => at,
            _ => return Some(()),
        };
        let start = item.body.start;
        if !t[start].is_ident("pub") {
            return Some(());
        }
        let crate_visible = t[start + 1]
            .opens('(')
            .is_some_and(|close| close == start + 3 && t[start + 2].is_ident("crate"));
        let exactly = |attr: &Range<usize>, check: &dyn Fn(Range<usize>) -> bool| {
            attr_args(t, attr, "cfg").is_some_and(check)
        };
        let feature = item.attrs.iter().any(|a| {
            exactly(a, &|args: Range<usize>| {
                args.len() == 3 && has_feature(t, args, "testing")
            })
        });
        let unit = item.attrs.iter().any(|a| {
            exactly(a, &|args: Range<usize>| {
                args.len() == 1 && t[args.start].is_ident("test")
            })
        });
        if !feature && !(crate_visible && unit) {
            out.insert(t[at].line);
        }
        Some(())
    });
    out
}

/// Phase 29a (criterion 4c): a `cfg(...)`, `cfg!(...)` or `cfg_attr(...)` that names both
/// `test` and `feature = "testing"` (the feature only, never `any(test, ...)`).
pub(crate) fn test_feature_cfgs(src: &Source) -> BTreeSet<usize> {
    let t = &src.toks;
    let mut out = BTreeSet::new();
    for i in src.all() {
        if !(t[i].is_ident("cfg") || t[i].is_ident("cfg_attr")) {
            continue;
        }
        let open = if t.get(i + 1).is_some_and(|x| x.is_punct('!')) {
            i + 2
        } else {
            i + 1
        };
        let Some(close) = t.get(open).and_then(|x| x.opens('(')) else {
            continue;
        };
        let args = open + 1..close;
        if args.clone().any(|k| t[k].is_ident("test")) && has_feature(t, args, "testing") {
            out.insert(t[i].line);
        }
    }
    out
}

/// Phase 29c (review of item 7, F3): in `rizzdb-index`, an item whose doc comment starts with
/// `**Test support**` or `**Test only**` (the bold may hold a trailing colon) has a `cfg`
/// requiring `feature = "testing"` on itself or on an enclosing block.
pub(crate) fn index_gates(src: &Source) -> BTreeSet<usize> {
    let t = &src.toks;
    let doc = |attr: &Range<usize>| match (attr.len(), &t[attr.start].kind) {
        (3, Kind::Ident(name)) if name == "doc" => match &t[attr.start + 2].kind {
            Kind::Lit(s) => Some(
                s.trim_start_matches(['r', '#', '"'])
                    .trim_start()
                    .to_owned(),
            ),
            _ => None,
        },
        _ => None,
    };
    let gated = |item: &Item| {
        item.attrs.iter().any(|attr| {
            attr_args(t, attr, "cfg").is_some_and(|args| {
                has_feature(t, args.clone(), "testing")
                    && !args.clone().any(|i| {
                        t[i].is_ident("not")
                            && t[i + 1].opens('(').is_some_and(|close| {
                                close == i + 5 && has_feature(t, i + 2..close, "testing")
                            })
                    })
            })
        })
    };
    let mut out = BTreeSet::new();
    walk(t, src.all(), &false, &mut |item, &enclosing| {
        let own = gated(item);
        let marker = item.attrs.iter().find_map(doc).is_some_and(|text| {
            [
                "**Test support**",
                "**Test support:**",
                "**Test only**",
                "**Test only:**",
            ]
            .iter()
            .any(|m| text.starts_with(m))
        });
        if marker && !own && !enclosing && !item.body.is_empty() {
            out.insert(t[item.body.start].line);
        }
        Some(enclosing || own)
    });
    out
}

/// Phase 29b (M4, step Q3): `rizzdb_model` named in code (test code included).
pub(crate) fn model_uses(src: &Source) -> BTreeSet<usize> {
    src.toks
        .iter()
        .filter(|t| t.is_ident("rizzdb_model"))
        .map(|t| t.line)
        .collect()
}

/// Foundation types `rizzdb-txn` re-exports with `#[doc(hidden)]` methods, and the one engine
/// function that hands out a subscription (ADR-0041 decision 7).
const HIDDEN_NAMES: [&str; 6] = [
    "Subscription",
    "Published",
    "LockStats",
    "WaitHistogram",
    "Timed",
    "subscribe_at_current",
];
/// Hidden methods with distinctive names, reported after `.` or `::` on any receiver.
const HIDDEN_METHODS: [&str; 8] = [
    "cancel",
    "with_locks",
    "without_patches",
    "queued_mutations",
    "lock_ranked",
    "lock_std",
    "record_wait",
    "as_request",
];

/// Phase 29c (ADR-0041 decision 7): code of `rizzdb-query` or `rizzdb-bench` that names a hidden
/// foundation type or calls a distinctive hidden method.
pub(crate) fn hidden_calls(src: &Source) -> BTreeSet<usize> {
    let t = &src.toks;
    let mut out = BTreeSet::new();
    for i in src.all() {
        let Some(name) = t[i].ident() else { continue };
        let after_path = i >= 1 && (t[i - 1].is_punct('.') || (i >= 2 && path_sep(t, i - 2)));
        if HIDDEN_NAMES.contains(&name) || (HIDDEN_METHODS.contains(&name) && after_path) {
            out.insert(t[i].line);
        }
    }
    out
}

/// The two re-exports of `rizzdb_sync::locks` that `rizzdb-txn` may have (ADR-0041 decision 8),
/// by file name directly under `src/`.
const LOCK_REEXPORTS: [(&str, &str); 2] = [
    (
        "locks.rs",
        "pub use rizzdb_sync::locks::{BUCKETS, LockClass, LockStats, LockStatsSnapshot, WORK_BOUND, rank};",
    ),
    ("lib.rs", "pub use rizzdb_sync::locks::WaitHistogram;"),
];

/// Phase 29c (ADR-0041 decision 8): every `pub use` of `rizzdb_sync::locks` in `src` other than
/// the allowed one of its file, as `(line, statement)`; the second value says whether the file
/// holds its allowed re-export. A re-export through another path is not followed.
pub(crate) fn lock_reexports(src: &Source) -> (Vec<(usize, String)>, bool) {
    let t = &src.toks;
    let base = src.rel.rsplit('/').next().unwrap_or("");
    let allowed = LOCK_REEXPORTS
        .iter()
        .find(|(file, _)| *file == base && src.rel.ends_with(&format!("/src/{file}")))
        .map(|(_, stmt)| stmt.replace(' ', ""));
    let (mut found, mut seen) = (Vec::new(), false);
    for i in src.all() {
        if !(t[i].is_ident("pub") && t.get(i + 1).is_some_and(|x| x.is_ident("use"))) {
            continue;
        }
        let mut j = i + 2;
        if path_sep(t, j) {
            j += 2;
        }
        if !(t.get(j).is_some_and(|x| x.is_ident("rizzdb_sync")) && path_sep(t, j + 1)) {
            continue;
        }
        let names_locks = match t.get(j + 3) {
            Some(x) if x.is_ident("locks") => true,
            Some(x) => x
                .opens('{')
                .is_some_and(|close| (j + 4..close).any(|k| t[k].is_ident("locks"))),
            None => false,
        };
        let Some(end) = direct(t, i..t.len())
            .into_iter()
            .find(|&k| t[k].is_punct(';'))
        else {
            continue;
        };
        if !names_locks {
            continue;
        }
        let stmt: String = (i..=end)
            .map(|k| match &t[k].kind {
                Kind::Ident(s) | Kind::Lit(s) => s.clone(),
                Kind::Punct(c) | Kind::Open(c, _) | Kind::Close(c) => c.to_string(),
            })
            .collect();
        if allowed.as_deref() == Some(stmt.as_str()) {
            seen = true;
        } else {
            found.push((t[i].line, stmt));
        }
    }
    (found, seen)
}

/// Complete allowed workspace-to-workspace dependency DAG (ADR-0041): `(crate, normal_deps,
/// dev_deps)`. Every root workspace member must appear here; any new crate or edge requires
/// updating this table and amending `ADR-0041`.
///
/// Experimental crates under `experimental/` (`EXPERIMENTAL_CRATES`) are outside the root
/// workspace and forbidden from production core crates (`rizzdb`, `rizzdb-server`, engine layers).
const EXPERIMENTAL_CRATES: [&str; 3] = ["rizzdb-events", "rizzdb-http", "rizzdb-otel"];

const WORKSPACE_DAG: [(&str, &[&str], &[&str]); 17] = [
    ("xtask", &[], &[]),
    ("rizzdb-seed", &[], &[]),
    ("rizzdb-core", &[], &["rizzdb-seed"]),
    ("rizzdb-sql", &["rizzdb-core"], &[]),
    ("rizzdb-model", &["rizzdb-core", "rizzdb-seed"], &[]),
    (
        "rizzdb-log",
        &["rizzdb-core"],
        &["rizzdb-model", "rizzdb-seed"],
    ),
    ("rizzdb-sync", &["rizzdb-core", "rizzdb-log"], &[]),
    (
        "rizzdb-lsm",
        &["rizzdb-core", "rizzdb-log"],
        &["rizzdb-seed"],
    ),
    (
        "rizzdb-store",
        &["rizzdb-sync", "rizzdb-core", "rizzdb-log", "rizzdb-lsm"],
        &["rizzdb-seed"],
    ),
    (
        "rizzdb-index",
        &["rizzdb-sync", "rizzdb-core", "rizzdb-log"],
        &["rizzdb-seed"],
    ),
    (
        "rizzdb-txn",
        &[
            "rizzdb-sync",
            "rizzdb-core",
            "rizzdb-index",
            "rizzdb-log",
            "rizzdb-lsm",
            "rizzdb-store",
        ],
        &["rizzdb-model", "rizzdb-seed"],
    ),
    (
        "rizzdb-exec",
        &["rizzdb-core", "rizzdb-sql", "rizzdb-txn"],
        &["rizzdb-log", "rizzdb-seed"],
    ),
    (
        "rizzdb-query",
        &["rizzdb-core", "rizzdb-exec", "rizzdb-sql", "rizzdb-txn"],
        &["rizzdb-log", "rizzdb-model", "rizzdb-seed"],
    ),
    (
        "rizzdb",
        &["rizzdb-core", "rizzdb-log", "rizzdb-query", "rizzdb-txn"],
        &[],
    ),
    (
        "rizzdb-server",
        &[
            "rizzdb",
            "rizzdb-core",
            "rizzdb-log",
            "rizzdb-query",
            "rizzdb-txn",
        ],
        &[],
    ),
    (
        "rizzdb-demo-shop",
        &["rizzdb", "rizzdb-events", "rizzdb-http", "rizzdb-otel"],
        &[],
    ),
    (
        "rizzdb-bench",
        &[
            "rizzdb",
            "rizzdb-core",
            "rizzdb-events",
            "rizzdb-log",
            "rizzdb-lsm",
            "rizzdb-otel",
            "rizzdb-query",
            "rizzdb-txn",
        ],
        &["rizzdb-seed"],
    ),
];

fn is_workspace_crate(name: &str) -> bool {
    WORKSPACE_DAG.iter().any(|(c, _, _)| *c == name)
}

/// ADR-0041: a dependency edge `from -> to (kind)` against the workspace DAG. Every
/// workspace-to-workspace (and workspace-to-experimental) edge is allow-listed in [`WORKSPACE_DAG`]
/// (a crate's dev edge to itself is excepted), and `rizzdb-sync` / `rizzdb-index` also allow-list
/// their external dependencies.
pub(crate) fn edge_violates(from: &str, to: &str, kind: &str) -> bool {
    const BASE_OUT: [&str; 4] = ["rizzdb-core", "rizzdb-log", "loom", "shuttle"];
    const INDEX_OUT: [&str; 5] = [
        "rizzdb-core",
        "rizzdb-log",
        "rizzdb-sync",
        "roaring",
        "loom",
    ];
    const INDEX_DEV: [&str; 4] = ["rizzdb-seed", "proptest", "rand", "rand_chacha"];
    if from == to && kind == "dev" {
        return false;
    }
    if from == "rizzdb-sync" {
        return !BASE_OUT.contains(&to);
    }
    if from == "rizzdb-index" {
        return !INDEX_OUT.contains(&to) && !(kind == "dev" && INDEX_DEV.contains(&to));
    }
    if is_workspace_crate(to) || EXPERIMENTAL_CRATES.contains(&to) {
        let Some((_, normal, dev)) = WORKSPACE_DAG.iter().find(|(c, _, _)| *c == from) else {
            return true;
        };
        return match kind {
            "normal" => !normal.contains(&to),
            "dev" => !normal.contains(&to) && !dev.contains(&to),
            _ => true,
        };
    }
    false
}

/// The edge rule over lines of the form `FROM -> TO (KIND)` (the fixture's form).
pub(crate) fn edge_lines(src: &Source) -> BTreeSet<usize> {
    (1..=src.lines.len())
        .filter(|&l| {
            let line = src.lines[l - 1].split("//").next().unwrap_or("");
            let f: Vec<&str> = line.split_whitespace().collect();
            f.len() == 4
                && f[1] == "->"
                && edge_violates(
                    f[0],
                    f[2],
                    f[3].trim_start_matches('(').trim_end_matches(')'),
                )
        })
        .collect()
}

/// Whether an item is gated on `#[cfg(feature = "testing")]`.
fn testing_only(toks: &[Tok], item: &Item) -> bool {
    item.attrs.iter().any(|attr| {
        attr_args(toks, attr, "cfg").is_some_and(|args| has_feature(toks, args, "testing"))
    })
}

/// Scans `use` items in `src` (outside test/testing items) for imports of `std::sync::Mutex` or
/// `std::sync::RwLock`.
fn std_sync_imports(src: &Source) -> (bool, bool) {
    let t = &src.toks;
    let (mut has_mutex, mut has_rwlock) = (false, false);
    walk(t, src.all(), &(), &mut |item, ()| {
        if test_only(t, item) || testing_only(t, item) {
            return None;
        }
        let body = item.body.clone();
        let mut j = body.start;
        if j < body.end && t[j].is_ident("pub") {
            j += 1;
            if j < body.end
                && let Some(close) = t[j].opens('(')
            {
                j = close + 1;
            }
        }
        if j < body.end && t[j].is_ident("use") {
            j += 1;
            if path_sep(t, j) {
                j += 2;
            }
            if j + 5 < body.end
                && t[j].is_ident("std")
                && path_sep(t, j + 1)
                && t[j + 3].is_ident("sync")
                && path_sep(t, j + 4)
            {
                let target = j + 6;
                if t.get(target).is_some_and(|x| x.is_ident("Mutex")) {
                    has_mutex = true;
                } else if t.get(target).is_some_and(|x| x.is_ident("RwLock")) {
                    has_rwlock = true;
                } else if t.get(target).is_some_and(|x| x.is_punct('*')) {
                    has_mutex = true;
                    has_rwlock = true;
                } else if let Some(close) = t.get(target).and_then(|x| x.opens('{')) {
                    for tok in &t[target + 1..close] {
                        if tok.is_ident("Mutex") {
                            has_mutex = true;
                        } else if tok.is_ident("RwLock") {
                            has_rwlock = true;
                        }
                    }
                }
            }
        }
        Some(())
    });
    (has_mutex, has_rwlock)
}

/// Skips an optional turbofish `::<...>` starting at `pos` (where `t[pos]` is `:`), returning the
/// index immediately after `>` if present, else `pos`.
fn skip_turbofish(t: &[Tok], pos: usize) -> usize {
    if !path_sep(t, pos) || !t.get(pos + 2).is_some_and(|x| x.is_punct('<')) {
        return pos;
    }
    let mut depth = 0usize;
    let mut k = pos + 2;
    while k < t.len() {
        if t[k].is_punct('<') {
            depth += 1;
        } else if t[k].is_punct('>') {
            depth -= 1;
            if depth == 0 {
                return k + 1;
            }
        }
        k += 1;
    }
    pos
}

/// Whether `t[pos..]` starts with `::new` or `::default` (optionally after a `::<...>` turbofish).
fn is_ctor_suffix(t: &[Tok], pos: usize) -> bool {
    let after = skip_turbofish(t, pos);
    path_sep(t, after)
        && t.get(after + 2)
            .is_some_and(|x| x.is_ident("new") || x.is_ident("default"))
}

/// ADR-0019: raw `std::sync::{Mutex, RwLock}` constructors and any `std::sync::RwLock` type in
/// engine production code without a `// lock: <rank or justification>` marker (prefer
/// `rizzdb_sync::sync` or `locks::ranked` and document every raw `std::sync` lock explicitly).
pub(crate) fn std_locks(src: &Source) -> BTreeSet<usize> {
    let t = &src.toks;
    let (imports_mutex, imports_rwlock) = std_sync_imports(src);
    let mut uses = BTreeSet::new();
    walk(t, src.all(), &(), &mut |item, ()| {
        if test_only(t, item) || testing_only(t, item) {
            return None;
        }
        // Skip `use` statements themselves; imports are handled via `std_sync_imports`.
        let mut head = item.body.start;
        if head < item.body.end && t[head].is_ident("pub") {
            head += 1;
            if head < item.body.end
                && let Some(close) = t[head].opens('(')
            {
                head = close + 1;
            }
        }
        if head < item.body.end && t[head].is_ident("use") {
            return None;
        }
        for i in direct(t, item.body.clone()) {
            // Explicit `std::sync::RwLock` (type or constructor).
            if i + 6 < t.len()
                && t[i].is_ident("std")
                && path_sep(t, i + 1)
                && t[i + 3].is_ident("sync")
                && path_sep(t, i + 4)
                && t[i + 6].is_ident("RwLock")
            {
                uses.insert(t[i + 6].line);
                continue;
            }
            // Explicit `std::sync::Mutex::new` / `default` (including turbofish).
            if i + 6 < t.len()
                && t[i].is_ident("std")
                && path_sep(t, i + 1)
                && t[i + 3].is_ident("sync")
                && path_sep(t, i + 4)
                && t[i + 6].is_ident("Mutex")
                && is_ctor_suffix(t, i + 7)
            {
                uses.insert(t[i + 6].line);
                continue;
            }
            let preceded_by_path = i >= 2 && path_sep(t, i - 2);
            if preceded_by_path {
                continue;
            }
            if (imports_rwlock && t[i].is_ident("RwLock"))
                || (imports_mutex && t[i].is_ident("Mutex") && is_ctor_suffix(t, i + 1))
            {
                uses.insert(t[i].line);
            }
        }
        Some(())
    });
    uses.iter()
        .copied()
        .filter(|&l| !marked(src, l, "// lock:", &uses))
        .collect()
}

// --- The driver. ---

/// The files under `dirs` (recursively, `target` directories skipped) that `keep` accepts,
/// sorted.
fn files(dirs: &[PathBuf], keep: &dyn Fn(&Path) -> bool) -> Res<Vec<PathBuf>> {
    fn visit(dir: &Path, keep: &dyn Fn(&Path) -> bool, out: &mut Vec<PathBuf>) -> Res<()> {
        let entries =
            std::fs::read_dir(dir).map_err(|e| format!("cannot list {}: {e}", dir.display()))?;
        for entry in entries {
            let path = entry
                .map_err(|e| format!("cannot list {}: {e}", dir.display()))?
                .path();
            if path.is_dir() {
                if path
                    .file_name()
                    .is_none_or(|n| n != "target" && n != ".git")
                {
                    visit(&path, keep, out)?;
                }
            } else if keep(&path) {
                out.push(path);
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    for dir in dirs {
        visit(dir, keep, &mut out)?;
    }
    out.sort();
    Ok(out)
}

fn is_rust(path: &Path) -> bool {
    path.extension().is_some_and(|e| e == "rs")
}

/// A Rust file that is not a test file by its name (`*tests.rs`, `*_loom.rs`, or under `src/**/tests/`).
fn is_production_name(path: &Path) -> bool {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy())
        .unwrap_or_default();
    let mut after_src = false;
    let in_src_tests = path.components().any(|c| {
        if c.as_os_str() == "src" {
            after_src = true;
            false
        } else {
            after_src && c.as_os_str() == "tests"
        }
    });
    is_rust(path) && !in_src_tests && !name.ends_with("tests.rs") && !name.ends_with("_loom.rs")
}

/// The `src` directory of every crate under `crates/`.
fn crate_srcs(root: &Path) -> Res<Vec<PathBuf>> {
    let dir = root.join("crates");
    let mut out = Vec::new();
    for entry in std::fs::read_dir(&dir).map_err(|e| format!("cannot list crates/: {e}"))? {
        let src = entry
            .map_err(|e| format!("cannot list crates/: {e}"))?
            .path()
            .join("src");
        if src.is_dir() {
            out.push(src);
        }
    }
    out.sort();
    Ok(out)
}

struct Lint<'a> {
    root: &'a Path,
    rust_cache: RefCell<HashMap<PathBuf, Rc<Source>>>,
}

impl<'a> Lint<'a> {
    fn new(root: &'a Path) -> Self {
        Self {
            root,
            rust_cache: RefCell::new(HashMap::new()),
        }
    }

    fn rust(&self, path: &Path) -> Res<Rc<Source>> {
        if let Some(src) = self.rust_cache.borrow().get(path) {
            return Ok(Rc::clone(src));
        }
        let src = Rc::new(Source::rust(self.root, path)?);
        self.rust_cache
            .borrow_mut()
            .insert(path.to_path_buf(), Rc::clone(&src));
        Ok(src)
    }

    /// Runs `rule` on the fixtures and requires exactly their `// VIOLATION:` lines. Returns
    /// `hits/expected` for the summary line.
    fn fixture(&self, name: &str, fixtures: &[&str], rule: Rule<'_>) -> Res<String> {
        let (mut expected, mut hits, mut wrong) = (0, 0, Vec::new());
        for fixture in fixtures {
            let path = self.root.join("tests/fixtures").join(fixture);
            let src = if is_rust(&path) {
                Source::rust(self.root, &path)
            } else {
                Source::text(self.root, &path)
            }
            .map_err(|e| format!("the {name} fixture: {e}"))?;
            let want: BTreeSet<usize> = (1..=src.lines.len())
                .filter(|&l| src.lines[l - 1].contains("// VIOLATION:"))
                .collect();
            if want.is_empty() {
                return Err(format!(
                    "the {name} fixture {} has no '// VIOLATION:' line",
                    src.rel
                ));
            }
            let got = rule(&src);
            expected += want.len();
            hits += got.intersection(&want).count();
            wrong.extend(got.symmetric_difference(&want).map(|&l| src.report(l)));
        }
        if !wrong.is_empty() {
            return Err(format!(
                "the {name} check does not report exactly the fixture's '// VIOLATION:' lines; wrong or missing:\n{}",
                wrong.join("\n")
            ));
        }
        Ok(format!("{hits}/{expected}"))
    }

    /// Runs a token rule over `paths`; an error lists the reported lines under `message`.
    fn scan(&self, paths: &[PathBuf], message: &str, rule: Rule<'_>) -> Res<()> {
        let mut report = Vec::new();
        for path in paths {
            let src = self.rust(path)?;
            report.extend(rule(&src).into_iter().map(|l| src.report(l)));
        }
        if report.is_empty() {
            Ok(())
        } else {
            Err(format!("{message}:\n{}", report.join("\n")))
        }
    }

    fn non_empty(&self, name: &str, paths: Vec<PathBuf>) -> Res<Vec<PathBuf>> {
        if paths.is_empty() {
            return Err(format!("no source files found for the {name} check"));
        }
        Ok(paths)
    }

    fn cargo(&self, dir: &Path, args: &[&str]) -> Res<(bool, String)> {
        let out = Command::new("cargo")
            .args(args)
            .current_dir(dir)
            .output()
            .map_err(|e| format!("cannot run cargo {}: {e}", args.join(" ")))?;
        let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
        text.push_str(&String::from_utf8_lossy(&out.stderr));
        Ok((out.status.success(), text))
    }

    /// ADR-0011: clippy flags every disallowed method and type of `clippy.toml` on the fixture
    /// crate, which uses each path once: the configuration is active and names no path that
    /// does not exist.
    fn clippy_config(&self) -> Res<()> {
        let toml = std::fs::read_to_string(self.root.join("clippy.toml"))
            .map_err(|e| format!("cannot read clippy.toml: {e}"))?;
        let expected = toml.lines().filter(|l| l.contains("path = ")).count();
        if expected == 0 {
            return Err("clippy.toml lists no disallowed path".into());
        }
        let stamp_path = self.root.join("target/xtask-clippy-fixture.stamp");
        let no_cache = std::env::var_os("XTASK_NO_CACHE").is_some_and(|v| !v.is_empty());
        if !no_cache {
            let stamp = self.clippy_fixture_stamp(&toml)?;
            if std::fs::read_to_string(&stamp_path).ok().as_deref() == Some(stamp.as_str()) {
                println!(
                    "check-disallowed: ok ({expected}/{expected} methods and types flagged, cached)"
                );
                return Ok(());
            }
        }
        let (ok, output) = self.cargo(
            &self.root.join("tests/fixtures/disallowed"),
            &["clippy", "--quiet", "--", "-D", "warnings"],
        )?;
        let missing: Vec<&str> = output
            .lines()
            .filter(|l| {
                l.contains("does not refer to a reachable")
                    || l.contains("does not refer to an existing")
            })
            .collect();
        if !missing.is_empty() {
            return Err(format!(
                "clippy.toml lists a path that does not exist:\n{}",
                missing.join("\n")
            ));
        }
        let flagged = output
            .lines()
            .filter(|l| {
                l.contains("use of a disallowed method") || l.contains("use of a disallowed type")
            })
            .count();
        if ok || flagged != expected {
            return Err(format!(
                "expected {expected} disallowed-method/type errors, got {flagged} (clippy passed: {ok})\n{output}"
            ));
        }
        if let Some(parent) = stamp_path.parent() {
            let stamp = self.clippy_fixture_stamp(&toml)?;
            let _ = std::fs::create_dir_all(parent);
            let _ = std::fs::write(&stamp_path, &stamp);
        }
        println!("check-disallowed: ok ({flagged}/{expected} methods and types flagged)");
        Ok(())
    }

    /// Deterministic FNV-1a fingerprint over every file that can change the `clippy.toml` fixture
    /// check's outcome. `tests/fixtures/disallowed/Cargo.lock` is untracked and absent on fresh
    /// checkouts until clippy runs, so it is hashed when present.
    fn clippy_fixture_stamp(&self, clippy_toml: &str) -> Res<String> {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        let mut mix = |bytes: &[u8]| {
            for &b in bytes {
                h ^= u64::from(b);
                h = h.wrapping_mul(0x0100_0000_01b3);
            }
            h ^= 0xff;
            h = h.wrapping_mul(0x0100_0000_01b3);
        };
        mix(clippy_toml.as_bytes());
        for rel in [
            "rust-toolchain.toml",
            "tests/fixtures/disallowed/Cargo.toml",
            "tests/fixtures/disallowed/src/main.rs",
        ] {
            let data = std::fs::read(self.root.join(rel))
                .map_err(|e| format!("cannot read {rel}: {e}"))?;
            mix(&data);
        }
        match std::fs::read(self.root.join("tests/fixtures/disallowed/Cargo.lock")) {
            Ok(data) => mix(&data),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => mix(b"<missing>"),
            Err(e) => {
                return Err(format!(
                    "cannot read tests/fixtures/disallowed/Cargo.lock: {e}"
                ));
            }
        }
        Ok(format!("{h:016x}\n"))
    }

    fn slot(&self) -> Res<()> {
        let fixture = self.fixture("slot", &["slot/reads.rs"], &slot_reads)?;
        let mut dirs = Vec::new();
        for name in [
            "rizzdb-txn",
            "rizzdb-store",
            "rizzdb-query",
            "rizzdb-lsm",
            "rizzdb-index",
        ] {
            let dir = self.root.join("crates").join(name).join("src");
            if !dir.is_dir() {
                return Err(format!(
                    "the slot check's directory crates/{name}/src does not exist (moved? update its scope)"
                ));
            }
            dirs.push(dir);
        }
        let paths = self.non_empty("slot", files(&dirs, &is_production_name)?)?;
        self.scan(
            &paths,
            "positional slot reads without Row::slot or a '// slot:' marker",
            &slot_reads,
        )?;
        println!(
            "check-disallowed: slot reads ok ({} files; fixture: {fixture} flagged)",
            paths.len()
        );
        Ok(())
    }

    fn dispatch(&self) -> Res<()> {
        let fixture = self.fixture("dispatch", &["dispatch/types.rs"], &|s| {
            dispatch_uses(s, &CODEC_FNS)
        })?;
        let codec = self.root.join("crates/rizzdb-log/src/codec.rs");
        let skip = [
            self.root.join("crates/rizzdb-core/src/types.rs"),
            self.root.join("crates/rizzdb-core/src/value.rs"),
            codec.clone(),
        ];
        let bench = self.root.join("crates/rizzdb-bench");
        let paths = self.non_empty(
            "dispatch",
            files(&crate_srcs(self.root)?, &|p| {
                is_production_name(p) && !p.starts_with(&bench) && !skip.iter().any(|s| s == p)
            })?,
        )?;
        let message =
            "Decimal, Date or Timestamp variants named outside the dispatch point (ADR-0026)";
        self.scan(&paths, message, &|s| dispatch_uses(s, &[]))?;
        self.scan(&[codec], message, &|s| dispatch_uses(s, &CODEC_FNS))?;
        println!(
            "check-disallowed: type dispatch ok ({} files; fixture: {fixture} flagged)",
            paths.len() + 1
        );
        Ok(())
    }

    /// ADR-0028: the only `unsafe` code is the counting allocator of `rizzdb-memory`
    /// (`peak.rs`); the workspace lint is `deny`, so this keeps any other file from allowing it.
    fn unsafe_code(&self) -> Res<()> {
        let peak = self.root.join("crates/rizzdb-bench/src/peak.rs");
        let text =
            std::fs::read_to_string(&peak).map_err(|e| format!("cannot read peak.rs: {e}"))?;
        if !text.contains("allow(unsafe_code)") {
            return Err("crates/rizzdb-bench/src/peak.rs no longer allows unsafe code; update this check and ADR-0028".into());
        }
        let paths = files(&[self.root.join("crates"), self.root.join("tests")], &|p| {
            is_rust(p) && p != peak
        })?;
        let mut report = Vec::new();
        for path in &paths {
            let src = Source::rust(self.root, path)?;
            report.extend(unsafe_words(&src).into_iter().map(|l| src.report(l)));
        }
        if !report.is_empty() {
            return Err(format!(
                "unsafe code outside crates/rizzdb-bench/src/peak.rs (ADR-0028):\n{}",
                report.join("\n")
            ));
        }
        println!(
            "check-disallowed: unsafe confined to peak.rs ok ({} files)",
            paths.len()
        );
        Ok(())
    }

    fn loom(&self) -> Res<()> {
        let fixture = self.fixture(
            "loom-name",
            &["loom/names.rs", "loom/gated_loom.rs"],
            &loom_names,
        )?;
        let paths = self.non_empty("loom-name", files(&crate_srcs(self.root)?, &is_rust)?)?;
        self.scan(
            &paths,
            "fn or mod names that the loom filter 'loom_' would select outside cfg(loom) code",
            &loom_names,
        )?;
        println!(
            "check-disallowed: loom names ok ({} files; fixture: {fixture} flagged)",
            paths.len()
        );
        Ok(())
    }

    fn raw_parts(&self) -> Res<()> {
        let fixture = self.fixture("raw-parts", &["raw_parts/uses.rs"], &raw_parts_uses)?;
        let mut dirs = crate_srcs(self.root)?;
        dirs.push(self.root.join("tests/model/src"));
        dirs.push(self.root.join("tests/seed/src"));
        let skip = [
            self.root.join("crates/rizzdb-core/src/batch.rs"),
            self.root.join("crates/rizzdb-lsm/src/decode_sink.rs"),
            self.root.join("crates/rizzdb-lsm/src/encoding/decode.rs"),
            self.root.join("crates/rizzdb-lsm/src/encoding/select.rs"),
        ];
        let paths = self.non_empty(
            "raw-parts",
            files(&dirs, &|p| {
                is_production_name(p) && !skip.iter().any(|s| s == p)
            })?,
        )?;
        self.scan(
            &paths,
            "Column::raw_parts_mut outside batch.rs and the column decoders (decode_sink.rs, encoding/{decode,select}.rs)",
            &raw_parts_uses,
        )?;
        println!(
            "check-disallowed: raw parts confined ok ({} files; fixture: {fixture} flagged)",
            paths.len()
        );
        Ok(())
    }

    /// Phase 29a (criterion 4): no build without dev-dependencies has test machinery.
    fn testing_feature(&self) -> Res<()> {
        let tree_fixture = self.fixture("tree-feature", &["testing/tree.txt"], &tree_features)?;
        let args = [
            "tree",
            "--quiet",
            "-e",
            "features,no-dev",
            "--workspace",
            "--target",
            "all",
        ];
        let (ok, tree) = self.cargo(self.root, &args)?;
        if !ok || !tree.lines().any(|l| l.starts_with("rizzdb-txn v")) {
            return Err(format!("cargo {} failed:\n{tree}", args.join(" ")));
        }
        let src = Source::from_text("cargo tree", &tree);
        let found: Vec<String> = tree_features(&src)
            .into_iter()
            .map(|l| src.lines[l - 1].clone())
            .collect();
        if !found.is_empty() {
            return Err(format!(
                "a build without dev-dependencies enables a testing or verify feature:\n{}",
                found.join("\n")
            ));
        }
        let unified = self.test_features_alone()?;
        let gate_fixture = self.fixture("testing-gate", &["testing/gates.rs"], &testing_gates)?;
        let paths = self.non_empty("testing-gate", files(&crate_srcs(self.root)?, &is_rust)?)?;
        self.scan(
            &paths,
            "'mod testing' or 'struct TestHooks' without the attribute '#[cfg(feature = \"testing\")]'",
            &testing_gates,
        )?;
        let cfg_fixture = self.fixture("testing-cfg", &["testing/cfgs.rs"], &test_feature_cfgs)?;
        self.scan(
            &paths,
            "a cfg naming both test and feature = \"testing\" (use the feature only)",
            &test_feature_cfgs,
        )?;
        println!(
            "check-disallowed: testing feature ok (cargo tree no-dev, all targets: none; each of {unified} crates' tests alone enable their test features; fixture: {tree_fixture} flagged; testing gates: {} files, fixture: {gate_fixture} flagged; test-and-feature cfgs: fixture: {cfg_fixture} flagged)",
            paths.len()
        );
        Ok(())
    }

    /// Each workspace crate's tests, built alone (`cargo nextest run -p <crate>`), enable the test
    /// feature of every workspace crate they build (`testing`, else `type-oracle`): a per-crate
    /// reproduce runs the same oracles and hooks as a `--workspace` run, where features unify.
    /// Returns how many crates were checked.
    fn test_features_alone(&self) -> Res<usize> {
        let (ok, meta) = self.cargo(
            self.root,
            &["metadata", "--quiet", "--format-version", "1", "--no-deps"],
        )?;
        let meta: serde_json::Value = serde_json::from_str(meta.trim())
            .map_err(|e| format!("cargo metadata is not JSON (ok: {ok}): {e}"))?;
        let packages = meta["packages"]
            .as_array()
            .ok_or("cargo metadata lists no packages")?;
        let mut wanted = std::collections::BTreeMap::new();
        let mut names = Vec::new();
        for package in packages {
            let name = package["name"].as_str().ok_or("a package without a name")?;
            names.push(name.to_owned());
            let features = &package["features"];
            if let Some(feature) = ["testing", "type-oracle"]
                .into_iter()
                .find(|f| features.get(*f).is_some())
            {
                wanted.insert(name.to_owned(), feature);
            }
        }
        if !wanted.contains_key("rizzdb-txn") {
            return Err("cargo metadata: rizzdb-txn has no testing feature".into());
        }
        let mut missing = Vec::new();
        for name in &names {
            let args = [
                "tree",
                "--quiet",
                "-p",
                name,
                "-e",
                "normal,dev",
                "--target",
                "all",
                "-f",
                "{p} [{f}]",
                "--prefix",
                "none",
            ];
            let (ok, tree) = self.cargo(self.root, &args)?;
            if !ok {
                return Err(format!("cargo {} failed:\n{tree}", args.join(" ")));
            }
            let mut seen = std::collections::BTreeSet::new();
            for line in tree.lines() {
                let Some((dep, rest)) = line.split_once(' ') else {
                    continue;
                };
                let Some(feature) = wanted.get(dep) else {
                    continue;
                };
                if dep == name || !seen.insert(dep) {
                    continue;
                }
                let features = rest
                    .rsplit_once('[')
                    .map_or("", |(_, f)| f.trim_end_matches(']'));
                if !features.split(',').any(|f| f == *feature) {
                    missing.push(format!("{name}: {dep}/{feature}"));
                }
            }
        }
        if !missing.is_empty() {
            return Err(format!(
                "a crate's tests built alone do not enable a dependency's test feature (enable it \
                 in the crate's dev-dependencies or its own `testing` feature):\n{}",
                missing.join("\n")
            ));
        }
        Ok(names.len())
    }

    fn index_gates(&self) -> Res<()> {
        let fixture = self.fixture("index-gate", &["index_gates/gates.rs"], &index_gates)?;
        let src = self.root.join("crates/rizzdb-index/src");
        // `src/testing.rs` and the files below `src/testing/` are a module gated in `lib.rs`.
        let paths = self.non_empty(
            "index-gate",
            files(std::slice::from_ref(&src), &|p| {
                is_rust(p) && p != src.join("testing.rs") && !p.starts_with(src.join("testing"))
            })?,
        )?;
        self.scan(
            &paths,
            "a test-support item of rizzdb-index without a 'feature = \"testing\"' gate",
            &index_gates,
        )?;
        println!(
            "check-disallowed: index test gates ok ({} files; fixture: {fixture} flagged)",
            paths.len()
        );
        Ok(())
    }

    fn model(&self) -> Res<()> {
        let fixture = self.fixture("model-use", &["model/uses.rs"], &model_uses)?;
        let bench = self.root.join("crates/rizzdb-bench/src");
        let paths = self.non_empty(
            "model-use",
            files(&crate_srcs(self.root)?, &|p| {
                is_rust(p) && !p.starts_with(&bench)
            })?,
        )?;
        self.scan(
            &paths,
            "rizzdb_model named under crates/*/src outside rizzdb-bench (unit tests use rizzdb_seed)",
            &model_uses,
        )?;
        println!(
            "check-disallowed: model uses ok ({} files; fixture: {fixture} flagged)",
            paths.len()
        );
        Ok(())
    }

    /// Phase 29c (ADR-0041 decisions 2, 7 and 8): the invariants crate privacy enforced while
    /// the foundation and the index code were modules of `rizzdb-txn`.
    fn foundation(&self) -> Res<()> {
        let edge_fixture = self.fixture("dependency-edge", &["deps/edges.txt"], &edge_lines)?;
        let (ok, metadata) = self.cargo(
            self.root,
            &["metadata", "--quiet", "--format-version", "1", "--no-deps"],
        )?;
        let json: serde_json::Value = serde_json::from_str(&metadata)
            .map_err(|e| format!("cargo metadata (passed: {ok}) did not print JSON: {e}"))?;
        let packages = json["packages"]
            .as_array()
            .ok_or("cargo metadata lists no packages")?;
        let (mut edges, mut members) = (Vec::new(), BTreeSet::new());
        let mut unknown = Vec::new();
        for pkg in packages {
            let from = pkg["name"]
                .as_str()
                .ok_or("cargo metadata: a package without a name")?;
            if !is_workspace_crate(from) {
                unknown.push(from.to_owned());
            }
            members.insert(PathBuf::from(pkg["manifest_path"].as_str().unwrap_or("")));
            for dep in pkg["dependencies"]
                .as_array()
                .map_or(&[][..], Vec::as_slice)
            {
                let to = dep["name"]
                    .as_str()
                    .ok_or("cargo metadata: a dependency without a name")?;
                edges.push((
                    from.to_owned(),
                    to.to_owned(),
                    dep["kind"].as_str().unwrap_or("normal").to_owned(),
                ));
            }
        }
        if !unknown.is_empty() {
            return Err(format!(
                "workspace crate(s) not listed in WORKSPACE_DAG (add to tools/xtask/src/lint.rs and amend ADR-0041):\n{}",
                unknown.join("\n")
            ));
        }
        if !edges
            .iter()
            .any(|(f, t, k)| f == "rizzdb-txn" && t == "rizzdb-sync" && k == "normal")
        {
            return Err("cargo metadata lists no edge rizzdb-txn -> rizzdb-sync".into());
        }
        let bad: Vec<String> = edges
            .iter()
            .filter(|(f, t, k)| edge_violates(f, t, k))
            .map(|(f, t, k)| format!("{f} -> {t} ({k})"))
            .collect();
        if !bad.is_empty() {
            return Err(format!(
                "dependency edges against the workspace crate DAG (ADR-0041; update WORKSPACE_DAG and amend ADR-0041 for intentional layer changes):\n{}",
                bad.join("\n")
            ));
        }
        // No manifest outside the workspace's members names the two crates, so no crate escapes
        // the edge rule by not being a member. `refs/` holds other projects.
        let refs = self.root.join("refs");
        let manifests = files(&[self.root.to_path_buf()], &|p| {
            p.file_name().is_some_and(|n| n == "Cargo.toml") && !p.starts_with(&refs)
        })?;
        let mut outside = Vec::new();
        for manifest in &manifests {
            if *manifest == self.root.join("Cargo.toml") || members.contains(manifest) {
                continue;
            }
            let src = Source::text(self.root, manifest)?;
            if src
                .lines
                .iter()
                .any(|l| has_word(l, "rizzdb-sync", "-") || has_word(l, "rizzdb-index", "-"))
            {
                outside.push(src.rel);
            }
        }
        if !outside.is_empty() {
            return Err(format!(
                "a manifest outside the workspace's members names rizzdb-sync or rizzdb-index:\n{}",
                outside.join("\n")
            ));
        }

        let hidden_fixture =
            self.fixture("hidden-call", &["deps/hidden_calls.rs"], &hidden_calls)?;
        let mut dirs = Vec::new();
        for name in ["rizzdb-query", "rizzdb-bench"] {
            let dir = self.root.join("crates").join(name);
            if !dir.is_dir() {
                return Err(format!(
                    "the hidden-call check's directory crates/{name} does not exist"
                ));
            }
            dirs.push(dir);
        }
        let hidden = self.non_empty("hidden-call", files(&dirs, &is_rust)?)?;
        self.scan(
            &hidden,
            "rizzdb-query or rizzdb-bench names a re-exported foundation type or calls a #[doc(hidden)] method (ADR-0041 decision 7)",
            &hidden_calls,
        )?;

        let txn = files(&[self.root.join("crates/rizzdb-txn/src")], &is_rust)?;
        let (mut report, mut locks_seen) = (Vec::new(), false);
        for path in &txn {
            let src = self.rust(path)?;
            let (found, seen) = lock_reexports(&src);
            report.extend(
                found
                    .into_iter()
                    .map(|(l, stmt)| format!("{}:{l}: {stmt}", src.rel)),
            );
            locks_seen |= seen && src.rel.ends_with("/src/locks.rs");
        }
        if !locks_seen {
            report.push(
                "crates/rizzdb-txn/src/locks.rs: the re-export of the six lock items is missing"
                    .into(),
            );
        }
        if !report.is_empty() {
            return Err(format!(
                "rizzdb_txn::locks must re-export exactly BUCKETS, LockClass, LockStats, LockStatsSnapshot, WORK_BOUND and rank, and nothing else of rizzdb-txn but the root's WaitHistogram (ADR-0041 decision 8):\n{}",
                report.join("\n")
            ));
        }
        println!(
            "check-disallowed: dependency direction ok ({} edges; fixture: {edge_fixture} flagged; {} manifests); hidden calls ok ({} files; fixture: {hidden_fixture} flagged); lock re-exports ok ({} files)",
            edges.len(),
            manifests.len(),
            hidden.len(),
            txn.len()
        );
        Ok(())
    }
}

impl Lint<'_> {
    /// References name what exists, and Rust code does not cite history ([`crate::refs`]).
    fn references(&self) -> Res<()> {
        let known = crate::refs::Known::read(self.root)?;
        let dangling = |src: &Source| -> BTreeSet<usize> {
            (1..=src.lines.len())
                .filter(|&l| {
                    crate::refs::refs(&src.lines[l - 1])
                        .iter()
                        .any(|r| !known.exists(r))
                })
                .collect()
        };
        let fixture = self.fixture("reference", &["references/references.txt"], &dangling)?;
        let fixtures = self.root.join("tests/fixtures");
        let archive = self.root.join("docs/archive");
        let code = files(&[self.root.join("crates"), self.root.join("tests")], &|p| {
            is_rust(p) && !p.starts_with(&fixtures)
        })?;
        let mut docs = files(&[self.root.join("docs")], &|p| {
            p.extension().is_some_and(|e| e == "md") && !p.starts_with(&archive)
        })?;
        docs.extend(["README.md", "AGENTS.md"].map(|f| self.root.join(f)));
        let (mut report, mut history) = (Vec::new(), Vec::new());
        for path in code.iter().chain(&docs) {
            let src = Source::text(self.root, path)?;
            report.extend(dangling(&src).into_iter().map(|l| src.report(l)));
            if is_rust(path) {
                history.extend(
                    (1..=src.lines.len())
                        .filter(|&l| crate::refs::history_refs(&src.lines[l - 1]) > 0)
                        .map(|l| src.report(l)),
                );
            }
        }
        if !report.is_empty() {
            return Err(format!(
                "a reference to an ADR, issue or phase that does not exist, or in an old form (ADR 0034, `#45`; write ADR-0034, ISS-0045) ({}):\n{}",
                known.summary(),
                report.join("\n")
            ));
        }
        if !history.is_empty() {
            return Err(format!(
                "'Phase N' or 'ISS-XXXX' reference in Rust under crates/ or tests/ (a comment cites the decision (ADR-NNNN) or rule, not the issue or phase that wrote it; docs/development-process.md#identifiers):\n{}",
                history.join("\n")
            ));
        }
        println!(
            "check-disallowed: references ok ({} files, {}; fixture: {fixture} flagged)",
            code.len() + docs.len(),
            known.summary()
        );
        Ok(())
    }

    /// ADR-0019: every raw `std::sync::{Mutex, RwLock}` constructor and every `std::sync::RwLock`
    /// type in engine production code must carry an explicit `// lock: <rank or justification>`
    /// marker (prefer `rizzdb_sync::sync` or `locks::ranked`).
    fn std_locks(&self) -> Res<()> {
        let fixture = self.fixture("std-locks", &["locks/std_locks.rs"], &std_locks)?;
        let mut dirs = Vec::new();
        for name in [
            "rizzdb-core",
            "rizzdb-sql",
            "rizzdb-log",
            "rizzdb-lsm",
            "rizzdb-store",
            "rizzdb-index",
            "rizzdb-txn",
            "rizzdb-query",
        ] {
            let dir = self.root.join("crates").join(name).join("src");
            if !dir.is_dir() {
                return Err(format!(
                    "the std-locks check's directory crates/{name}/src does not exist"
                ));
            }
            dirs.push(dir);
        }
        let paths = self.non_empty(
            "std-locks",
            files(&dirs, &|p| {
                is_production_name(p)
                    && p.file_name().is_none_or(|n| n != "testing.rs")
                    && !p.components().any(|c| c.as_os_str() == "testing")
            })?,
        )?;
        self.scan(
            &paths,
            "raw std::sync::{Mutex, RwLock} in engine code without a '// lock:' rank/leaf justification (ADR-0019)",
            &std_locks,
        )?;
        println!(
            "check-disallowed: std locks ok ({} files; fixture: {fixture} flagged)",
            paths.len()
        );
        Ok(())
    }
    /// ADR-0066: outside `crates/rizzdb-sql/src/limits.rs`, no production code names a
    /// `MAX_*` query limit constant.
    fn query_limits(&self) -> Res<()> {
        let fixture = self.fixture("query-limits", &["limits/uses.rs"], &limit_uses)?;
        let limits = self.root.join("crates/rizzdb-sql/src/limits.rs");
        if !limits.is_file() {
            return Err(
                "the query-limits check's table crates/rizzdb-sql/src/limits.rs does not exist (moved? update its scope)"
                    .to_owned(),
            );
        }
        let mut dirs = Vec::new();
        for name in ["rizzdb-sql", "rizzdb-exec", "rizzdb-query", "rizzdb-server"] {
            let dir = self.root.join("crates").join(name).join("src");
            if !dir.is_dir() {
                return Err(format!(
                    "the query-limits check's directory crates/{name}/src does not exist"
                ));
            }
            dirs.push(dir);
        }
        let paths = self.non_empty(
            "query-limits",
            files(&dirs, &|p| is_production_name(p) && p != limits)?,
        )?;
        self.scan(
            &paths,
            "a MAX_* query limit named outside crates/rizzdb-sql/src/limits.rs (check through rizzdb_sql::Limit; ADR-0066)",
            &limit_uses,
        )?;
        println!(
            "check-disallowed: query limits ok ({} files; fixture: {fixture} flagged)",
            paths.len()
        );
        Ok(())
    }

    /// ADR-0068: a join's scoping rules are `BindScope`'s alone.
    fn scope_rules(&self) -> Res<()> {
        let fixture = self.fixture("scope-rules", &["scope/rules.rs"], &scope_rules)?;
        let ir = self.root.join("crates/rizzdb-sql/src/ir.rs");
        if !ir.is_file() {
            return Err(
                "the scope-rules check's namespace crates/rizzdb-sql/src/ir.rs does not exist (moved? update its scope)"
                    .to_owned(),
            );
        }
        let mut dirs = Vec::new();
        for name in ["rizzdb-sql", "rizzdb-exec", "rizzdb-query", "rizzdb-server"] {
            let dir = self.root.join("crates").join(name).join("src");
            if !dir.is_dir() {
                return Err(format!(
                    "the scope-rules check's directory crates/{name}/src does not exist"
                ));
            }
            dirs.push(dir);
        }
        let paths = self.non_empty(
            "scope-rules",
            files(&dirs, &|p| is_production_name(p) && p != ir)?,
        )?;
        self.scan(
            &paths,
            "a join scoping rule outside BindScope (resolve through push_join / close_join / star / resolve_local, or mark '// scope: <why>'; ADR-0068)",
            &scope_rules,
        )?;
        println!(
            "check-disallowed: scope rules ok ({} files; fixture: {fixture} flagged)",
            paths.len()
        );
        Ok(())
    }

    /// ADR-0080: production code of the execution and storage crates keeps no per-statement
    /// state in a thread-local; each remaining one carries a `// thread-local:` reason.
    fn thread_local_state(&self) -> Res<()> {
        let fixture = self.fixture("thread-locals", &["thread_locals/uses.rs"], &thread_locals)?;
        let mut dirs = Vec::new();
        for name in THREAD_LOCAL_CRATES {
            let dir = self.root.join("crates").join(name).join("src");
            if !dir.is_dir() {
                return Err(format!(
                    "the thread-locals check's directory crates/{name}/src does not exist"
                ));
            }
            dirs.push(dir);
        }
        let paths = self.non_empty("thread-locals", files(&dirs, &is_production_name)?)?;
        self.scan(
            &paths,
            "a thread_local! in an execution or storage crate without a '// thread-local: <why it holds no per-statement state>' marker (pass the statement explicitly; ADR-0080)",
            &thread_locals,
        )?;
        println!(
            "check-disallowed: thread-locals ok ({} files; fixture: {fixture} flagged)",
            paths.len()
        );
        Ok(())
    }

    /// ADR-0067: production code of the crates above `rizzdb-txn` reads ranges through the
    /// streaming cursors; each remaining whole-range read carries a `// whole-read:` reason.
    fn whole_range_reads(&self) -> Res<()> {
        let fixture = self.fixture("whole-reads", &["reads/whole.rs"], &whole_reads)?;
        let mut dirs = Vec::new();
        for name in ["rizzdb-query", "rizzdb-server", "rizzdb"] {
            let dir = self.root.join("crates").join(name).join("src");
            if !dir.is_dir() {
                return Err(format!(
                    "the whole-reads check's directory crates/{name}/src does not exist"
                ));
            }
            dirs.push(dir);
        }
        let paths = self.non_empty("whole-reads", files(&dirs, &is_production_name)?)?;
        self.scan(
            &paths,
            "a whole-range read outside rizzdb-txn without a '// whole-read: <why it is bounded>' marker (stream through scan_range_stream / index_ranges_stream; ADR-0067)",
            &whole_reads,
        )?;
        println!(
            "check-disallowed: whole-range reads ok ({} files; fixture: {fixture} flagged)",
            paths.len()
        );
        Ok(())
    }

    /// Canonical value semantics: outside `crates/rizzdb-core/src`, engine/server production code
    /// must go through `rizzdb_core::SqlSetKey` and `CastTarget`/`CastRegistry` rather than
    /// calling `sql_set_eq`/`sql_set_hash`, retired `PG_CAST_*` shims, or ad-hoc
    /// `Value::float(... as f64)` conversions.
    fn canonical_semantics(&self) -> Res<()> {
        let fixture = self.fixture(
            "canonical-semantics",
            &["semantics/canonical.rs"],
            &canonical_semantics,
        )?;
        let mut dirs = Vec::new();
        for name in [
            "rizzdb-sql",
            "rizzdb-exec",
            "rizzdb-log",
            "rizzdb-lsm",
            "rizzdb-store",
            "rizzdb-index",
            "rizzdb-txn",
            "rizzdb-query",
            "rizzdb-server",
        ] {
            let dir = self.root.join("crates").join(name).join("src");
            if !dir.is_dir() {
                return Err(format!(
                    "the canonical-semantics check's directory crates/{name}/src does not exist"
                ));
            }
            dirs.push(dir);
        }
        let paths = self.non_empty(
            "canonical-semantics",
            files(&dirs, &|p| {
                is_production_name(p)
                    && p.file_name().is_none_or(|n| n != "testing.rs")
                    && !p.components().any(|c| c.as_os_str() == "testing")
            })?,
        )?;
        self.scan(
            &paths,
            "duplicate SQL set equality/hashing, retired PG_CAST_* shim, or ad-hoc Value::float(... as f64) outside rizzdb-core (use rizzdb_core::semantics)",
            &canonical_semantics,
        )?;
        println!(
            "check-disallowed: canonical semantics ok ({} files; fixture: {fixture} flagged)",
            paths.len()
        );
        Ok(())
    }
}

/// Runs every rule; the error is the first failing rule's report.
pub(crate) fn check_disallowed(root: &Path) -> Res<()> {
    let lint = Lint::new(root);
    lint.clippy_config()?;
    lint.slot()?;
    lint.std_locks()?;
    lint.dispatch()?;
    lint.unsafe_code()?;
    lint.loom()?;
    lint.raw_parts()?;
    lint.canonical_semantics()?;
    lint.query_limits()?;
    lint.whole_range_reads()?;
    lint.thread_local_state()?;
    lint.scope_rules()?;
    lint.testing_feature()?;
    lint.index_gates()?;
    lint.model()?;
    lint.references()?;
    lint.foundation()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(rule: Rule<'_>, rel: &str, text: &str) -> Vec<usize> {
        rule(&Source::from_rust(rel, text).unwrap())
            .into_iter()
            .collect()
    }

    /// Every fixture: the rule reports exactly the marked lines (what a run checks first).
    #[test]
    fn every_rule_reports_exactly_its_fixture_lines() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let lint = Lint::new(&root);
        let cases: &[(&str, &[&str], Rule<'_>)] = &[
            ("slot", &["slot/reads.rs"], &slot_reads),
            ("std-locks", &["locks/std_locks.rs"], &std_locks),
            ("dispatch", &["dispatch/types.rs"], &|s| {
                dispatch_uses(s, &CODEC_FNS)
            }),
            (
                "loom",
                &["loom/names.rs", "loom/gated_loom.rs"],
                &loom_names,
            ),
            ("raw-parts", &["raw_parts/uses.rs"], &raw_parts_uses),
            (
                "canonical-semantics",
                &["semantics/canonical.rs"],
                &canonical_semantics,
            ),
            ("query-limits", &["limits/uses.rs"], &limit_uses),
            ("whole-reads", &["reads/whole.rs"], &whole_reads),
            ("thread-locals", &["thread_locals/uses.rs"], &thread_locals),
            ("scope-rules", &["scope/rules.rs"], &scope_rules),
            ("tree", &["testing/tree.txt"], &tree_features),
            ("gates", &["testing/gates.rs"], &testing_gates),
            ("cfgs", &["testing/cfgs.rs"], &test_feature_cfgs),
            ("index-gates", &["index_gates/gates.rs"], &index_gates),
            ("model", &["model/uses.rs"], &model_uses),
            ("edges", &["deps/edges.txt"], &edge_lines),
            ("hidden", &["deps/hidden_calls.rs"], &hidden_calls),
        ];
        for &(name, fixtures, rule) in cases {
            lint.fixture(name, fixtures, rule).unwrap();
        }
    }

    /// What reading tokens adds over reading lines: code in a macro's input, code split over
    /// lines, and code after a test module.
    #[test]
    fn rules_see_macro_input_and_split_code() {
        assert_eq!(
            lines(
                &|s| dispatch_uses(s, &[]),
                "a.rs",
                "fn f() {\n    assert!(matches!(t, DataType\n        ::Date));\n}"
            ),
            [3]
        );
        assert_eq!(
            lines(
                &slot_reads,
                "a.rs",
                "fn f() {\n    dbg!(row\n        .values()\n        [0]);\n}"
            ),
            [3]
        );
        assert_eq!(
            lines(
                &slot_reads,
                "a.rs",
                "#[cfg(test)]\nmod tests {\n    fn t() { r.values()[0]; }\n}\nfn after() { r.values()[1]; }"
            ),
            [5]
        );
        assert_eq!(
            lines(
                &raw_parts_uses,
                "a.rs",
                "fn f() { vec![c.raw_parts_mut()]; }"
            ),
            [1]
        );
        assert_eq!(
            lines(
                &std_locks,
                "a.rs",
                "use std::sync::Mutex;\nfn f() {\n    let _ = vec![Mutex\n        ::new(1)];\n}"
            ),
            [3]
        );
    }

    #[test]
    fn a_fixture_must_be_reported_exactly() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let lint = Lint::new(&root);
        // A rule that reports nothing, and a rule that reports an unmarked line, both fail.
        assert!(
            lint.fixture("slot", &["slot/reads.rs"], &|_| BTreeSet::new())
                .is_err()
        );
        assert!(
            lint.fixture("slot", &["slot/reads.rs"], &|s| {
                let mut all = slot_reads(s);
                all.insert(1);
                all
            })
            .is_err()
        );
    }

    #[test]
    fn lock_reexports_are_exact() {
        let check = |rel: &str, text: &str| lock_reexports(&Source::from_rust(rel, text).unwrap());
        let six = "pub use rizzdb_sync::locks::{\n    BUCKETS, LockClass, LockStats, LockStatsSnapshot, WORK_BOUND, rank};";
        assert_eq!(check("crates/rizzdb-txn/src/locks.rs", six), (vec![], true));
        assert_eq!(
            check(
                "crates/rizzdb-txn/src/lib.rs",
                "pub use rizzdb_sync::locks::WaitHistogram;"
            ),
            (vec![], true)
        );
        // The same statement in another file, one name more, and a brace group naming `locks`.
        assert_eq!(check("crates/rizzdb-txn/src/other.rs", six).0.len(), 1);
        assert_eq!(
            check(
                "crates/rizzdb-txn/src/lib.rs",
                "pub use rizzdb_sync::locks::{WaitHistogram, Timed};"
            )
            .0
            .len(),
            1
        );
        assert_eq!(
            check(
                "crates/rizzdb-txn/src/lib.rs",
                "pub use ::rizzdb_sync::{locks, x};"
            )
            .0
            .len(),
            1
        );
        // Not a re-export of the locks, and not `pub`.
        assert_eq!(
            check(
                "crates/rizzdb-txn/src/lib.rs",
                "pub use rizzdb_sync::section::X; use rizzdb_sync::locks::Y;"
            ),
            (vec![], false)
        );
    }

    #[test]
    fn words_have_boundaries() {
        assert!(has_word("a rizzdb-sync b", "rizzdb-sync", "-"));
        assert!(!has_word("rizzdb-sync-x", "rizzdb-sync", "-"));
        assert!(!has_word("my_unsafe", "unsafe", ""));
        assert!(has_word("x(unsafe)", "unsafe", ""));
    }

    #[test]
    fn unsafe_words_ignores_strings_and_comments_and_flags_code() {
        let code = r##"
// unsafe and unsafe_code in a comment are ignored
/// doc comment mentioning unsafe_code
fn ok() {
    let _a = "unsafe page_path rejected";
    let _b = r#"allow(unsafe_code)"#;
}
#[allow(unsafe_code)]
fn bad_attr() {}
unsafe fn bad_fn() {}
fn bad_block() { unsafe {} }
macro_rules! bad_mac { () => { unsafe {} }; }
"##;
        let src = Source::from_rust("sample.rs", code).unwrap();
        assert_eq!(
            unsafe_words(&src),
            BTreeSet::from([8, 10, 11, 12]),
            "expected only code/attribute/macro lines to be flagged"
        );
    }
}
