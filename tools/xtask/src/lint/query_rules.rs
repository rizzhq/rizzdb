//! Query, planner, SQL limits, and canonical-semantics lint rules.

use crate::tokens::{Kind, Tok, direct, named, path_sep, test_only};
use std::collections::BTreeSet;

use super::safety_rules::testing_only;
use super::{Source, marked, walk};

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

/// Single type-dispatch point (`docs/internals/sql-and-types.md`): one type-dispatch point. Outside test code and the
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

/// The `MAX_*` constants of `crates/rizzdb-sql/src/limits.rs`.
const LIMIT_CONSTS: [&str; 10] = [
    "MAX_TOKENS",
    "MAX_EXPR_DEPTH",
    "MAX_TREE_DEPTH",
    "MAX_ARITH_CHAIN",
    "MAX_AST_NODES",
    "MAX_COLUMNS",
    "MAX_TABLE_CONSTRAINTS",
    "MAX_CTES",
    "MAX_JOINS",
    "MAX_WINDOWS",
];

/// Frontend query limits (`docs/internals/sql-and-types.md`): a frontend limit is named outside test code only through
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
/// `Vec` or `Batch` (`docs/internals/query-execution.md`).
/// The execution and storage crates the thread-locals check covers (ADR-0080).
pub(super) const THREAD_LOCAL_CRATES: [&str; 11] = [
    "rizzdb-core",
    "rizzdb-sql",
    "rizzdb-funcs",
    "rizzdb-exec",
    "rizzdb-query",
    "rizzdb-txn",
    "rizzdb-seg",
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

/// Streaming row cursors (`ADR-0080`, `docs/internals/query-execution.md`): outside `rizzdb-txn`, a range is read through the streaming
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

const UNBUDGETED_BLOB_FNS: [&str; 3] =
    ["resolve_slot_cow", "resolve_row_slots", "resolve_row_owned"];

/// ADR-0089 / ADR-0119: query, index, and storage read modules must resolve out-of-row `.blb`
/// values through pre-I/O `ReadBudget` helpers (`resolve_*_budgeted` or `Txn::resolve_*`), never
/// raw `.read_blob(`, `.resolve_all(`, or unbudgeted `blobs::resolve_slot_cow` /
/// `resolve_row_slots` / `resolve_row_owned` unless justified with `// blob-budget: <reason>`.
pub(crate) fn unbudgeted_blob_reads(src: &Source) -> BTreeSet<usize> {
    let t = &src.toks;
    let mut hits = BTreeSet::new();
    let mut starts = std::collections::BTreeMap::new();
    walk(t, src.all(), &(), &mut |item, ()| {
        if test_only(t, item) || testing_only(t, item) {
            return None;
        }
        for i in direct(t, item.body.clone()) {
            if i + 2 < t.len()
                && t[i].is_punct('.')
                && (t[i + 1].is_ident("read_blob") || t[i + 1].is_ident("resolve_all"))
                && t[i + 2].opens('(').is_some()
            {
                let line = t[i + 1].line;
                hits.insert(line);
                starts.entry(line).or_insert_with(|| statement_start(t, i));
            }
            if i + 1 < t.len()
                && t[i]
                    .ident()
                    .is_some_and(|id| UNBUDGETED_BLOB_FNS.contains(&id))
                && t[i + 1].opens('(').is_some()
            {
                let is_method_or_def = i > 0 && (t[i - 1].is_punct('.') || t[i - 1].is_ident("fn"));
                if !is_method_or_def {
                    let line = t[i].line;
                    hits.insert(line);
                    starts.entry(line).or_insert_with(|| statement_start(t, i));
                }
            }
        }
        Some(())
    });
    let marker = "// blob-budget:";
    hits.iter()
        .copied()
        .filter(|&l| {
            let start = starts.get(&l).copied().unwrap_or(l);
            let in_statement = (start..l).any(|k| {
                src.lines
                    .get(k - 1)
                    .is_some_and(|text| text.contains(marker))
            });
            !(marked(src, l, marker, &hits) || in_statement || marked(src, start, marker, &hits))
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

/// Single FROM-clause namespace (`ADR-0062`, `docs/internals/sql-and-types.md`): the FROM clause's scoping rules live in `BindScope`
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
