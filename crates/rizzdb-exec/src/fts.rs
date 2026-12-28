//! Full-text search as an access path. The `fts_match` / `MATCH ... AGAINST` conjuncts of
//! `WHERE` read the rows they match; `ORDER BY bm25(...) DESC LIMIT n` with no other
//! condition reads only the top-ranked page; and each full-text call (`fts_match`,
//! `MATCH ... AGAINST`, `bm25`) is a column computed for the rows read. The index a call
//! names is resolved at each run, against the indexes the snapshot has.

use rizzdb_core::FxMap;

use rizzdb_core::ctx::Reservation;
use rizzdb_core::{Batch, Column, ColumnId, DataType, Error, IndexDef, Result, RowId, TableDef};
use rizzdb_core::{TableId, Value};
use rizzdb_sql::{ColumnBinding, ScopeId, SlotId, TypedExpr};
use rizzdb_txn::Candidates;

use crate::expr::{Env, eval_row};
use crate::storage::{Batches, Storage};

/// The most rows a top-ranked page reads (`OFFSET` + `LIMIT`); a deeper page reads every
/// match.
const TOP_K_MAX_ASK: usize = 4_096;

/// Whether `name` is a full-text function.
pub(crate) fn is_fts(name: &str) -> bool {
    matches!(name, "FTS_MATCH" | "FTS_MATCH_COLS" | "BM25")
}

/// A full-text call: whether a row matches, or its BM25 score.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Call {
    kind: Kind,
    index: Index,
    /// The query text (a literal or a parameter); `None` for `bm25()`, which takes the
    /// query of the statement's one `WHERE` match.
    query: Option<TypedExpr>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Match,
    Bm25,
}

/// How a call names its index.
#[derive(Clone, Debug, PartialEq)]
// mem-bounded: O(schema) FTS index column list
enum Index {
    /// The table's one full-text index.
    Single,
    /// By name (a literal or a parameter).
    Named(TypedExpr),
    /// By the columns it covers (`MATCH (cols) AGAINST (...)`).
    Cols(Vec<ColumnId>),
}

impl Call {
    /// The call `e` is, `None` when it is no full-text call or one outside this path (wrong
    /// arity, computed arguments): the old engine reports those.
    fn of(e: &TypedExpr, slots: &[ColumnId]) -> Option<Self> {
        let TypedExpr::Func { name, args, .. } = e else {
            return None;
        };
        let value = |e: &TypedExpr| -> Option<TypedExpr> {
            matches!(e, TypedExpr::Literal(..) | TypedExpr::Param { .. }).then(|| e.clone())
        };
        let (kind, index, query) = match (name.as_str(), args.as_slice()) {
            ("FTS_MATCH", [q]) => (Kind::Match, Index::Single, Some(value(q)?)),
            ("FTS_MATCH", [i, q]) => (Kind::Match, Index::Named(value(i)?), Some(value(q)?)),
            ("BM25", []) => (Kind::Bm25, Index::Single, None),
            ("BM25", [q]) => (Kind::Bm25, Index::Single, Some(value(q)?)),
            ("BM25", [i, q]) => (Kind::Bm25, Index::Named(value(i)?), Some(value(q)?)),
            ("FTS_MATCH_COLS", [cols @ .., q]) if !cols.is_empty() => {
                let cols = cols
                    .iter()
                    .map(|c| match c {
                        TypedExpr::Column(b) if b.depth == 0 => slots.get(b.slot.0).copied(),
                        _ => None,
                    })
                    .collect::<Option<_>>()?;
                (Kind::Match, Index::Cols(cols), Some(value(q)?))
            }
            _ => return None,
        };
        Some(Self { kind, index, query })
    }

    /// Whether the call tests a match (else it scores).
    pub(crate) fn is_match(&self) -> bool {
        self.kind == Kind::Match
    }

    fn data_type(&self) -> DataType {
        match self.kind {
            Kind::Match => DataType::Bool,
            Kind::Bm25 => DataType::Float64,
        }
    }

    /// The name used in errors about the call's arguments.
    fn context(&self) -> &'static str {
        match (self.kind, &self.index, &self.query) {
            (Kind::Match, Index::Single, _) => "fts_match(query)",
            (Kind::Match, Index::Named(_), _) => "fts_match(index_name, query)",
            (Kind::Match, Index::Cols(_), _) => "AGAINST(query)",
            (Kind::Bm25, Index::Named(_), _) => "bm25(index_name, query)",
            (Kind::Bm25, _, _) => "bm25(query)",
        }
    }
}

/// Replaces each full-text call in `e` by a column at slot `base + k`, `k` the call's
/// position in `calls` (added when new); `false` when a call is outside this path.
pub(crate) fn extract(
    e: &mut TypedExpr,
    base: usize,
    slots: &[ColumnId],
    calls: &mut Vec<Call>,
) -> bool {
    if let TypedExpr::Func { name, .. } = e
        && is_fts(name)
    {
        let Some(call) = Call::of(e, slots) else {
            return false;
        };
        let k = match calls.iter().position(|c| *c == call) {
            Some(k) => k,
            None => {
                calls.push(call);
                calls.len() - 1
            }
        };
        *e = TypedExpr::Column(ColumnBinding {
            scope: ScopeId(0),
            slot: SlotId(base + k),
            depth: 0,
            data_type: calls[k].data_type(),
        });
        return true;
    }
    let mut ok = true;
    e.for_each_child_mut(|c| ok = ok && extract(c, base, slots, calls));
    ok
}

/// The full-text calls of a statement and how its read uses them.
#[derive(Clone, Debug)]
// mem-bounded: O(schema) or O(query) compiled plan, predicate, or catalog metadata
pub(crate) struct Fts {
    /// Each call, computed as the column after the read's table columns (and any JSON-path
    /// projections), in order.
    pub(crate) calls: Vec<Call>,
    /// The calls that are conjuncts of `WHERE`: the read takes the rows all of them match.
    pub(crate) wheres: Vec<usize>,
    /// The top-ranked page that answers the statement, when it has that shape.
    pub(crate) top_k: Option<TopK>,
    /// Filter facts over the non-FTS conjuncts of `WHERE` (used for bitmap/JSON-bitmap
    /// intersection, ordered-stop prefiltering, counts, and facets).
    pub(crate) non_fts_facts: crate::access::Facts,
    /// Non-FTS residual filter expression (remapped to `[columns..., projs...]`), if any.
    pub(crate) non_fts_filter: Option<TypedExpr>,
    /// Whether `non_fts_filter` still references an FTS call (e.g. inside `OR`/`NOT`).
    pub(crate) non_fts_filter_has_fts: bool,
}

/// `ORDER BY bm25(...) DESC [, keys] LIMIT n [OFFSET m]` over the rows of one `WHERE` match
/// (optionally intersected with bitmap/JSON-bitmap filters).
#[derive(Clone, Debug)]
pub(crate) struct TopK {
    /// The `bm25` call the order starts with.
    pub(crate) order: usize,
    /// Whether later sort keys break ties of the score, so every row tied with the last one
    /// of the page is read.
    pub(crate) ties: bool,
    /// `OFFSET` + `LIMIT`.
    pub(crate) ask: usize,
}

impl Call {
    /// The call as `EXPLAIN` names it.
    pub(crate) fn label(&self) -> String {
        let q = self.query.as_ref().map_or_else(String::new, |q| {
            crate::explain::expr(q, &|i| format!("${i}"))
        });
        match self.kind {
            Kind::Match => format!("fts_match({q})"),
            Kind::Bm25 => format!("bm25({q})"),
        }
    }
}

impl Fts {
    /// The `EXPLAIN` line of the full-text read of `table`; `tie_keys` sort keys follow the
    /// score.
    pub(crate) fn line(&self, table: &str, tie_keys: usize) -> String {
        let mut line = format!("FtsIndexScan {table}");
        let wheres: Vec<String> = self.wheres.iter().map(|k| self.calls[*k].label()).collect();
        if !wheres.is_empty() {
            line.push_str(&format!(" match=[{}]", wheres.join(", ")));
        }
        if let Some(k) = &self.top_k {
            let ties = if k.ties { tie_keys } else { 0 };
            line.push_str(&format!(" top_k={} ties={ties}", k.ask));
        }
        line
    }
}

impl TopK {
    /// The page when it holds at most [`TOP_K_MAX_ASK`] rows.
    pub(crate) fn of(order: usize, ties: bool, ask: usize) -> Option<Self> {
        (ask <= TOP_K_MAX_ASK).then_some(Self { order, ties, ask })
    }
}

/// An index and query a call resolves to.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Spec {
    index: String,
    query: String,
}

/// What `bm25()` takes: the one `WHERE` match, a `NULL` query, or nothing (an error).
#[derive(Clone, Copy)]
enum Default<'s> {
    None,
    Null,
    Spec(&'s Spec),
}

/// A computed column's values.
// mem-bounded: bounded by FTS candidate set and query ReadBudget
enum Computed {
    /// Whether the row is in the set; `None` matches no row.
    Match(Option<Candidates>),
    /// The row's score, `0.0` when it has none.
    Score(Option<FxMap<RowId, f32>>),
}

/// Resolves the intersection of all `WHERE` full-text match conjuncts to an exact `Candidates`
/// set; returns `Ok(None)` when `fts.wheres` is empty, or `Ok(Some(empty))` if any query is `NULL`.
pub(crate) fn resolve_where_candidates(
    fts: &Fts,
    t: TableId,
    def: &TableDef,
    env: &Env<'_>,
    storage: &dyn Storage,
) -> Result<Option<Candidates>> {
    if fts.wheres.is_empty() {
        return Ok(None);
    }
    let indexes = storage.indexes_of(t);
    let mut specs: Vec<Spec> = Vec::with_capacity(fts.wheres.len());
    for k in &fts.wheres {
        match resolve(&fts.calls[*k], def, &indexes, Default::None, env)? {
            Some(s) if !specs.contains(&s) => specs.push(s),
            Some(_) => {}
            None => return Ok(Some(Candidates::new())),
        }
    }
    let mut matched: Option<Candidates> = None;
    for s in &specs {
        let set = storage.fts_matched(&s.index, &s.query, matched.as_ref())?;
        matched = Some(match matched {
            Some(m) => m.and(&set),
            None => set,
        });
        if matched.as_ref().is_some_and(Candidates::is_empty) {
            return Ok(matched);
        }
    }
    Ok(matched)
}

impl Fts {
    /// Whether this plan computes any BM25 rank call.
    pub(crate) fn has_bm25(&self) -> bool {
        self.calls.iter().any(|c| matches!(c.kind, Kind::Bm25))
    }
}

/// Decorates a materialized batch (e.g. the `<= limit` winning rows of late-materialized Top-N)
/// with the computed FTS columns (`fts_match`, `bm25`), restricting BM25 scoring strictly to
/// `batch.row_ids` rather than scoring all matching rows of the table.
pub(crate) fn decorate_batch(
    fts: &Fts,
    t: TableId,
    def: &TableDef,
    mut batch: Batch,
    env: &Env<'_>,
    storage: &dyn Storage,
) -> Result<Batch> {
    let indexes = storage.indexes_of(t);
    let mut wheres: Vec<Spec> = Vec::new();
    let mut null_where = false;
    for k in &fts.wheres {
        match resolve(&fts.calls[*k], def, &indexes, Default::None, env)? {
            Some(s) if !wheres.contains(&s) => wheres.push(s),
            Some(_) => {}
            None => null_where = true,
        }
    }
    let default = match wheres.as_slice() {
        [one] if !null_where => Default::Spec(one),
        [] if null_where => Default::Null,
        _ => Default::None,
    };
    let specs = fts
        .calls
        .iter()
        .map(|c| resolve(c, def, &indexes, default, env))
        .collect::<Result<Vec<_>>>()?;
    let mut win_set = Candidates::new();
    for id in &batch.row_ids {
        win_set.insert(id.sequence);
    }
    let mut sets: FxMap<&Spec, Candidates> = FxMap::new();
    let mut scores: FxMap<&Spec, FxMap<RowId, f32>> = FxMap::new();
    for (call, s) in fts.calls.iter().zip(&specs) {
        match (call.kind, s) {
            (Kind::Match, Some(s)) if !sets.contains_key(s) => {
                let m = if batch.row_ids.is_empty() {
                    Candidates::new()
                } else {
                    storage.fts_matched(&s.index, &s.query, Some(&win_set))?
                };
                sets.insert(s, m);
            }
            (Kind::Bm25, Some(s)) if !scores.contains_key(s) => {
                let ranked = if batch.row_ids.is_empty() {
                    Vec::new()
                } else {
                    storage.fts_ranked(
                        &s.index,
                        &s.query,
                        Some(&win_set),
                        batch.row_ids.len(),
                        false,
                    )?
                };
                scores.insert(s, ranked.into_iter().collect());
            }
            _ => {}
        }
    }
    for (call, s) in fts.calls.iter().zip(&specs) {
        let computed = match (call.kind, s) {
            (kind, None) => empty(kind),
            (Kind::Match, Some(s)) => Computed::Match(sets.get(s).cloned()),
            (Kind::Bm25, Some(s)) => Computed::Score(scores.get(s).cloned()),
        };
        batch.columns.push(computed.to_column(&batch.row_ids));
    }
    Ok(batch)
}

/// Evaluates the BM25 Top-K candidate page for `fts.top_k` (including score ties when `tk.ties`
/// is set) without fetching table rows. Returns `Ok(None)` when the `top_k` fast path does not
/// apply (for example when non-FTS predicates could not be answered exactly by bitmaps).
pub(crate) fn rank_top_k_page(
    fts: &Fts,
    t: TableId,
    def: &TableDef,
    within_top_k: Option<&Candidates>,
    top_k_empty: bool,
    env: &Env<'_>,
    storage: &dyn Storage,
) -> Result<Option<Vec<(RowId, f32)>>> {
    let Some(tk) = &fts.top_k else {
        return Ok(None);
    };
    let indexes = storage.indexes_of(t);
    let mut wheres: Vec<Spec> = Vec::new();
    let mut null_where = false;
    for k in &fts.wheres {
        match resolve(&fts.calls[*k], def, &indexes, Default::None, env)? {
            Some(s) if !wheres.contains(&s) => wheres.push(s),
            Some(_) => {}
            None => null_where = true,
        }
    }
    let default = match wheres.as_slice() {
        [one] if !null_where => Default::Spec(one),
        [] if null_where => Default::Null,
        _ => Default::None,
    };
    let specs = fts
        .calls
        .iter()
        .map(|c| resolve(c, def, &indexes, default, env))
        .collect::<Result<Vec<_>>>()?;
    if null_where {
        return Ok(Some(Vec::new()));
    }
    let top_k_filter_ok = fts.non_fts_facts.conjuncts == 0 || within_top_k.is_some() || top_k_empty;
    if !(top_k_filter_ok && wheres.len() == 1 && specs[tk.order].as_ref() == Some(&wheres[0])) {
        return Ok(None);
    }
    if top_k_empty || tk.ask == 0 {
        return Ok(Some(Vec::new()));
    }
    let spec = &wheres[0];
    let page = storage.fts_ranked(&spec.index, &spec.query, within_top_k, tk.ask, tk.ties)?;
    Ok(Some(page))
}

/// The table read by the full-text path: uses `fts_ranked` with optional `within_top_k` when
/// `top_k` applies, else delegates matched candidates to `read_matched` (which runs unified
/// `choose_with_base` for bitmap/JSON-bitmap intersection and ordered-stop prefiltering) or
/// `fallback` when no `WHERE` match applies. Each batch is decorated with the computed FTS columns.
#[allow(clippy::too_many_arguments)]
pub(crate) fn open<'a>(
    fts: &'a Fts,
    t: TableId,
    def: &'a TableDef,
    within_top_k: Option<&Candidates>,
    top_k_empty: bool,
    env: &Env<'a>,
    storage: &'a dyn Storage,
    fetch_ids: impl FnOnce(&[RowId]) -> Result<Batch>,
    read_matched: impl FnOnce(&Candidates) -> Result<Batches<'a>>,
    fallback: impl FnOnce() -> Result<Batches<'a>>,
) -> Result<Batches<'a>> {
    let indexes = storage.indexes_of(t);
    let mut wheres: Vec<Spec> = Vec::new();
    let mut null_where = false;
    for k in &fts.wheres {
        match resolve(&fts.calls[*k], def, &indexes, Default::None, env)? {
            Some(s) if !wheres.contains(&s) => wheres.push(s),
            Some(_) => {}
            None => null_where = true,
        }
    }
    let default = match wheres.as_slice() {
        [one] if !null_where => Default::Spec(one),
        [] if null_where => Default::Null,
        _ => Default::None,
    };
    let specs = fts
        .calls
        .iter()
        .map(|c| resolve(c, def, &indexes, default, env))
        .collect::<Result<Vec<_>>>()?;
    if null_where {
        return Ok(Box::new(std::iter::empty()));
    }
    let mut held = Reservation::new(env.rc);
    let can_spill = storage.create_spill_file().is_some();
    let top_k_filter_ok = fts.non_fts_facts.conjuncts == 0 || within_top_k.is_some() || top_k_empty;
    let top = fts.top_k.as_ref().filter(|tk| {
        top_k_filter_ok && wheres.len() == 1 && specs[tk.order].as_ref() == Some(&wheres[0])
    });
    if let Some(tk) = top {
        if top_k_empty {
            return Ok(Box::new(std::iter::empty()));
        }
        let spec = &wheres[0];
        let mut top_held = Reservation::new(env.rc);
        let top_res: Result<(Option<Batch>, Vec<Computed>, Reservation<'a>)> = {
            let _spec = can_spill.then(|| rizzdb_core::ctx::SpeculativeGuard::new(env.rc));
            (|| {
                let page = if tk.ask == 0 {
                    Vec::new()
                } else {
                    storage.fts_ranked(&spec.index, &spec.query, within_top_k, tk.ask, tk.ties)?
                };
                top_held.grow(page.len().saturating_mul(32))?;
                let mut set = Candidates::new();
                // The page's rows, in its rank order: the sort keeps that order among equal keys.
                let mut order: Vec<RowId> = Vec::with_capacity(page.len());
                for (id, _) in &page {
                    if set.insert(id.sequence) {
                        order.push(*id);
                    }
                }
                let mut computed = Vec::with_capacity(specs.len());
                for (call, s) in fts.calls.iter().zip(&specs) {
                    computed.push(match (call.kind, s) {
                        (_, None) => empty(call.kind),
                        (Kind::Match, Some(s)) if s == spec => Computed::Match(Some(set.clone())),
                        (Kind::Match, Some(s)) => Computed::Match(Some(storage.fts_matched(
                            &s.index,
                            &s.query,
                            Some(&set),
                        )?)),
                        (Kind::Bm25, Some(s)) if s == spec => {
                            Computed::Score(Some(page.iter().copied().collect()))
                        }
                        (Kind::Bm25, Some(s)) => Computed::Score(Some(
                            storage
                                .fts_ranked(&s.index, &s.query, Some(&set), page.len(), false)?
                                .into_iter()
                                .collect(),
                        )),
                    });
                }
                let batch = if order.is_empty() {
                    None
                } else {
                    let mut ids = order.clone();
                    ids.sort_unstable();
                    let batch = fetch_ids(&ids)?;
                    Some(in_order(batch, &order))
                };
                Ok((batch, computed, top_held))
            })()
        };
        match top_res {
            Ok((batch, computed, kept_held)) => {
                let batches: Batches<'a> = Box::new(batch.into_iter().map(Ok));
                return Ok(decorated(batches, computed, kept_held));
            }
            Err(Error::MemoryBudgetExceeded { .. }) if can_spill => {
                // Fall through to streaming `fts_matched` + `read_matched` so `RunSorter` can
                // spill when a tie-heavy top-k page or wide document fetch exceeds the pool.
            }
            Err(e) => return Err(e),
        }
    }
    let mut sets: FxMap<&Spec, Candidates> = FxMap::new();
    for (call, s) in fts.calls.iter().zip(&specs) {
        if let (Kind::Match, Some(s)) = (call.kind, s)
            && !sets.contains_key(s)
        {
            sets.insert(s, storage.fts_matched(&s.index, &s.query, None)?);
        }
    }
    let mut matched: Option<Candidates> = None;
    for s in &wheres {
        let set = sets.get(s).cloned().unwrap_or_default();
        matched = Some(match matched {
            Some(m) => m.and(&set),
            None => set,
        });
    }
    let mut scores: FxMap<&Spec, FxMap<RowId, f32>> = FxMap::new();
    for (call, s) in fts.calls.iter().zip(&specs) {
        if let (Kind::Bm25, Some(s)) = (call.kind, s)
            && !scores.contains_key(s)
        {
            env.rc.check_cancel()?;
            let limit = matched.as_ref().map_or(usize::MAX, |m| {
                usize::try_from(m.len()).unwrap_or(usize::MAX)
            });
            let ranked = if limit == 0 {
                Vec::new()
            } else {
                storage.fts_ranked(&s.index, &s.query, matched.as_ref(), limit, false)?
            };
            held.grow(ranked.len().saturating_mul(32))?;
            scores.insert(s, ranked.into_iter().collect());
        }
    }
    let computed = fts
        .calls
        .iter()
        .zip(&specs)
        .map(|(call, s)| match (call.kind, s) {
            (kind, None) => empty(kind),
            (Kind::Match, Some(s)) => Computed::Match(sets.get(s).cloned()),
            (Kind::Bm25, Some(s)) => Computed::Score(scores.get(s).cloned()),
        })
        .collect();
    let batches: Batches<'a> = match matched {
        Some(m) => read_matched(&m)?,
        None => fallback()?,
    };
    Ok(decorated(batches, computed, held))
}

/// The value of a call with a `NULL` query.
fn empty(kind: Kind) -> Computed {
    match kind {
        Kind::Match => Computed::Match(None),
        Kind::Bm25 => Computed::Score(Some(FxMap::new())),
    }
}

/// The index and query `call` resolves to; `None` for a `NULL` query.
fn resolve(
    call: &Call,
    def: &TableDef,
    indexes: &[IndexDef],
    default: Default<'_>,
    env: &Env<'_>,
) -> Result<Option<Spec>> {
    let index = match &call.index {
        Index::Single if call.query.is_none() => {
            return match default {
                Default::Spec(s) => Ok(Some(s.clone())),
                Default::Null => Ok(None),
                Default::None => Err(invalid(
                    "bm25() with no arguments requires a single fts_match / MATCH ... AGAINST \
                     predicate in WHERE",
                )),
            };
        }
        Index::Single => single_index(def, indexes)?,
        Index::Named(e) => {
            let Some(name) = text(e, call.context(), env)? else {
                let f = match call.kind {
                    Kind::Match => "fts_match",
                    Kind::Bm25 => "bm25",
                };
                return Err(invalid(format!("{f} index name must not be NULL")));
            };
            named_index(def, indexes, &name)?
        }
        Index::Cols(cols) => cols_index(def, indexes, cols)?,
    };
    let Some(q) = &call.query else {
        return Ok(None);
    };
    Ok(text(q, call.context(), env)?.map(|query| Spec {
        index: index.name.clone(),
        query,
    }))
}

/// The text a literal or parameter holds, `None` for `NULL`.
fn text(e: &TypedExpr, context: &str, env: &Env<'_>) -> Result<Option<String>> {
    match eval_row(e, &[], &[], env)? {
        Value::Text(s) => Ok(Some(s.to_string())),
        Value::Null => Ok(None),
        _ => Err(invalid(format!(
            "{context} expects a TEXT literal or parameter"
        ))),
    }
}

fn invalid(message: impl Into<String>) -> Error {
    Error::InvalidQuery {
        message: message.into(),
    }
}

fn single_index<'i>(def: &TableDef, indexes: &'i [IndexDef]) -> Result<&'i IndexDef> {
    let mut fts = indexes.iter().filter(|i| i.is_fulltext());
    match (fts.next(), fts.next()) {
        (Some(only), None) => Ok(only),
        (None, _) => Err(invalid(format!(
            "table {:?} has no FULLTEXT index",
            def.name
        ))),
        (Some(_), Some(_)) => Err(invalid(format!(
            "table {:?} has multiple FULLTEXT indexes; specify the index name explicitly",
            def.name
        ))),
    }
}

fn named_index<'i>(def: &TableDef, indexes: &'i [IndexDef], name: &str) -> Result<&'i IndexDef> {
    let idx = indexes.iter().find(|i| i.name == name).ok_or_else(|| {
        invalid(format!(
            "unknown FULLTEXT index {name:?} on table {:?}",
            def.name
        ))
    })?;
    if !idx.is_fulltext() {
        return Err(invalid(format!(
            "index {:?} on table {:?} is not a FULLTEXT index",
            idx.name, def.name
        )));
    }
    Ok(idx)
}

/// The full-text index over exactly `cols` (in order, else as a set).
fn cols_index<'i>(
    def: &TableDef,
    indexes: &'i [IndexDef],
    cols: &[ColumnId],
) -> Result<&'i IndexDef> {
    let set = |c: &[ColumnId]| {
        let mut c = c.to_vec();
        c.sort_unstable();
        c.dedup();
        c
    };
    let want = set(cols);
    indexes
        .iter()
        .find(|i| i.is_fulltext() && i.columns() == cols)
        .or_else(|| {
            indexes
                .iter()
                .find(|i| i.is_fulltext() && set(&i.columns()) == want)
        })
        .ok_or_else(|| {
            invalid(format!(
                "no FULLTEXT index on table {:?} matches the specified columns",
                def.name
            ))
        })
}

/// The rows of `batch` (in `RowId` order) in `order`, those it lacks left out.
fn in_order(batch: Batch, order: &[RowId]) -> Batch {
    let at: FxMap<RowId, usize> = batch
        .row_ids
        .iter()
        .enumerate()
        .map(|(i, id)| (*id, i))
        .collect();
    let rows: Vec<usize> = order.iter().filter_map(|id| at.get(id).copied()).collect();
    Batch {
        row_ids: rows.iter().map(|r| batch.row_ids[*r]).collect(),
        columns: batch.columns.iter().map(|c| c.gather(&rows)).collect(),
    }
}

impl Computed {
    fn to_column(&self, row_ids: &[RowId]) -> Column {
        let n = row_ids.len();
        match self {
            Computed::Match(set) => {
                let mut col = Column::with_capacity(DataType::Bool, n);
                for id in row_ids {
                    let hit = set.as_ref().is_some_and(|s| s.contains(id.sequence));
                    col.push(&Value::Bool(hit));
                }
                col
            }
            Computed::Score(scores) => {
                let mut col = Column::with_capacity(DataType::Float64, n);
                for id in row_ids {
                    let s = scores.as_ref().and_then(|m| m.get(id)).copied();
                    col.push(&Value::float(f64::from(s.unwrap_or(0.0))));
                }
                col
            }
        }
    }
}

/// `batches` with the computed columns appended to each.
fn decorated<'a>(
    batches: Batches<'a>,
    computed: Vec<Computed>,
    held: Reservation<'a>,
) -> Batches<'a> {
    Box::new(batches.map(move |b| {
        let _held = &held;
        let mut b = b?;
        for c in &computed {
            b.columns.push(c.to_column(&b.row_ids));
        }
        Ok(b)
    }))
}
