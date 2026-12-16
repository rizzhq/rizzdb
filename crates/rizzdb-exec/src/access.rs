//! The access paths of one table scan (ADR-0079): primary-key points and ranges, ordered-index
//! ranges and `IN` sets, bitmap and JSON-path bitmap candidates, and index extremes for
//! `ORDER BY key LIMIT n`. The plan keeps what the
//! filter says about each column; the paths and their prices are resolved at execution, from
//! the parameter values, the snapshot's indexes and its estimates, so a cached plan follows
//! both. A path narrows the rows read; the filter still runs on every row it hands out unless
//! the primary-key read answers each of its conjuncts.

use std::ops::{Bound, Range};

use rizzdb_core::ast::{CmpOp, Order};
use rizzdb_core::{
    ColumnId, DataType, IndexColumn, IndexId, IndexKind, KeyRange, Result, RowId, TableDef, Value,
    ValueRange,
};
use rizzdb_sql::TypedExpr;
use rizzdb_txn::{Candidates, IndexKeep, JsonBitmapPred};

use crate::cost::{
    BitmapCostInput, OrderedCostInput, estimate_bitmap_vs_scan, estimate_ordered_vs_scan,
};
use crate::expr::{Env, eval_row};
use crate::storage::{BitmapScan, FacetSelect, Storage};

/// The rows a table without an estimate is assumed to hold.
const ASSUMED_ROWS: u64 = 1 << 20;

/// The fewest entries an ordered-range estimate must count to be told from a small range.
const RANGE_ESTIMATE_MIN_ENTRIES: u64 = 4096;

/// What the filter and the sort say about the table's columns.
#[derive(Clone, Debug, Default)]
pub(crate) struct Facts {
    /// Conjuncts comparing a column with a constant or parameter: `(slot, op, value)`, the
    /// operator as seen from the column.
    cmps: Vec<(usize, CmpOp, TypedExpr)>,
    /// Conjuncts `column IN (...)`, or an `OR` of equalities of one column: `(slot, members)`.
    ins: Vec<(usize, Vec<Member>)>,
    /// Conjuncts testing a scalar at a JSON path of a column.
    json: Vec<JsonFact>,
    /// How many conjuncts the filter has.
    conjuncts: usize,
    /// The sort keys as table slots, when every key is a plain column.
    order: Option<Vec<(usize, Order)>>,
    /// Whether a limit may stop the read at the first rows of a matching order (no
    /// `DISTINCT`, and the plan has a limit).
    limited: bool,
}

/// A conjunct testing the scalar at `path` of the JSON column at `slot`, read as `target`
/// (`JSON_TEXT(col, 'path') = v`, `JSON_INT(col, 'path') IN (...)`, ...).
#[derive(Clone, Debug)]
struct JsonFact {
    slot: usize,
    path: String,
    target: DataType,
    test: JsonTest,
}

#[derive(Clone, Debug)]
enum JsonTest {
    /// A comparison (not `<>`), the operator as seen from the path.
    Cmp(CmpOp, TypedExpr),
    In(Vec<Member>),
}

/// The JSON column slot, normalized path and scalar type of a scalar JSON-path read of a
/// literal path.
fn json_path(e: &TypedExpr) -> Option<(usize, String, DataType)> {
    let TypedExpr::Func { name, args, .. } = e else {
        return None;
    };
    let target = match name.as_str() {
        "JSON_TEXT" => DataType::Text,
        "JSON_INT" => DataType::Int64,
        "JSON_FLOAT" => DataType::Float64,
        "JSON_BOOL" => DataType::Bool,
        _ => return None,
    };
    let [TypedExpr::Column(b), TypedExpr::Literal(Value::Text(p), _)] = args.as_slice() else {
        return None;
    };
    let path = p.strip_prefix("$.").unwrap_or(p);
    (b.depth == 0 && b.data_type == DataType::Json && !path.is_empty())
        .then(|| (b.slot.0, path.to_owned(), target))
}

/// The JSON-path test conjunct `c` is.
fn json_fact(c: &TypedExpr) -> Option<JsonFact> {
    let is_value = |e: &TypedExpr| matches!(e, TypedExpr::Literal(..) | TypedExpr::Param { .. });
    let ((slot, path, target), test) = match c {
        TypedExpr::Cmp { op, lhs, rhs } if *op != CmpOp::Ne => {
            if is_value(rhs) {
                (json_path(lhs)?, JsonTest::Cmp(*op, (**rhs).clone()))
            } else if is_value(lhs) {
                (
                    json_path(rhs)?,
                    JsonTest::Cmp(op.flipped(), (**lhs).clone()),
                )
            } else {
                return None;
            }
        }
        TypedExpr::InSet {
            expr,
            values,
            negated: false,
        } if !values.is_empty() => {
            let members = values.values().iter().cloned().map(Member::Value);
            (json_path(expr)?, JsonTest::In(members.collect()))
        }
        TypedExpr::Func { name, args, .. } if name == "PG_IN_LIST" && args.len() > 1 => {
            let members = args[1..]
                .iter()
                .map(|v| is_value(v).then(|| Member::Expr(v.clone())))
                .collect::<Option<_>>()?;
            (json_path(&args[0])?, JsonTest::In(members))
        }
        // `p = a OR p = b OR ...` over one path.
        TypedExpr::Or(..) => {
            let mut at = None;
            let mut members = Vec::new();
            let mut stack = vec![c];
            while let Some(n) = stack.pop() {
                if let TypedExpr::Or(a, b) = n {
                    stack.push(b);
                    stack.push(a);
                    continue;
                }
                let f = json_fact(n)?;
                let JsonTest::Cmp(CmpOp::Eq, v) = f.test else {
                    return None;
                };
                let p = (f.slot, f.path, f.target);
                if *at.get_or_insert_with(|| p.clone()) != p {
                    return None;
                }
                members.push(Member::Expr(v));
            }
            (at?, JsonTest::In(members))
        }
        _ => return None,
    };
    Some(JsonFact {
        slot,
        path,
        target,
        test,
    })
}

/// A member of an `IN` set: a constant or parameter of the query, or a value of a set.
#[derive(Clone, Debug)]
enum Member {
    Expr(TypedExpr),
    Value(Value),
}

/// The keys of a point read that answers the whole filter: its only conjunct pins one
/// column (`col = v`, `col IN (...)`).
#[derive(Clone, Debug)]
pub(crate) struct Points(Vec<Member>);

impl Points {
    /// The keys for a key column of type `dt`, sorted and distinct, `NULL`s dropped; `None`
    /// when one is of another type (the filter decides).
    pub(crate) fn values(&self, dt: DataType, env: &Env<'_>) -> Result<Option<Vec<Value>>> {
        member_values(&self.0, dt, env)
    }
}

/// `col = a OR col = b OR ...` over one column: its slot and the values.
fn or_of_equalities(e: &TypedExpr) -> Option<(usize, Vec<Member>)> {
    let mut slot = None;
    let mut out = Vec::new();
    let mut stack = vec![e];
    while let Some(n) = stack.pop() {
        if let TypedExpr::Or(a, b) = n {
            stack.push(b);
            stack.push(a);
            continue;
        }
        let (s, op, v) = column_cmp(n)?;
        if op != CmpOp::Eq || *slot.get_or_insert(s) != s {
            return None;
        }
        out.push(Member::Expr(v.clone()));
    }
    Some((slot?, out))
}

/// A comparison of a table column with a constant or parameter.
fn column_cmp(e: &TypedExpr) -> Option<(usize, CmpOp, &TypedExpr)> {
    let TypedExpr::Cmp { op, lhs, rhs } = e else {
        return None;
    };
    let is_value = |e: &TypedExpr| matches!(e, TypedExpr::Literal(..) | TypedExpr::Param { .. });
    match (&**lhs, &**rhs) {
        (TypedExpr::Column(b), v) if b.depth == 0 && is_value(v) => Some((b.slot.0, *op, v)),
        (v, TypedExpr::Column(b)) if b.depth == 0 && is_value(v) => {
            Some((b.slot.0, op.flipped(), v))
        }
        _ => None,
    }
}

/// The conjuncts of `filter`.
pub(crate) fn conjuncts(filter: &TypedExpr) -> Vec<&TypedExpr> {
    let mut out = Vec::new();
    let mut stack = vec![filter];
    while let Some(e) = stack.pop() {
        match e {
            TypedExpr::And(a, b) => {
                stack.push(b);
                stack.push(a);
            }
            other => out.push(other),
        }
    }
    out
}

/// The bounds of the values `op v` admits, `None` for `<>`.
fn bounds(op: CmpOp, v: Value) -> Option<(Bound<Value>, Bound<Value>)> {
    Some(match op {
        CmpOp::Eq => (Bound::Included(v.clone()), Bound::Included(v)),
        CmpOp::Ge => (Bound::Included(v), Bound::Unbounded),
        CmpOp::Gt => (Bound::Excluded(v), Bound::Unbounded),
        CmpOp::Le => (Bound::Unbounded, Bound::Included(v)),
        CmpOp::Lt => (Bound::Unbounded, Bound::Excluded(v)),
        CmpOp::Ne => return None,
    })
}

impl Facts {
    /// The value ranges of the comparisons with a constant of the column's type, which a
    /// table scan keeps rows inside of (`Float64` columns aside). A parameter's value is
    /// known only at execution: the filter decides those comparisons.
    pub(crate) fn literal_ranges(&self, def: &TableDef, slots: &[ColumnId]) -> Vec<ValueRange> {
        self.cmps
            .iter()
            .filter_map(|(slot, op, e)| {
                let TypedExpr::Literal(v, _) = e else {
                    return None;
                };
                let column = *slots.get(*slot)?;
                let dt = def.columns[column.index()].data_type;
                if *v == Value::Null || dt == DataType::Float64 || !dt.admits(v) {
                    return None;
                }
                let (lower, upper) = bounds(*op, v.clone())?;
                Some(ValueRange {
                    column,
                    lower,
                    upper,
                })
            })
            .collect()
    }

    /// The points the filter pins `slot` to, when that is all it says.
    pub(crate) fn only_points(&self, slot: usize) -> Option<Points> {
        if self.conjuncts != 1 {
            return None;
        }
        if let [(s, CmpOp::Eq, v)] = self.cmps.as_slice()
            && *s == slot
        {
            return Some(Points(vec![Member::Expr(v.clone())]));
        }
        if let [(s, members)] = self.ins.as_slice()
            && *s == slot
        {
            return Some(Points(members.clone()));
        }
        None
    }

    /// These facts with one more conjunct, `slot IN (values)`.
    pub(crate) fn with_in(&self, slot: usize, values: Vec<Value>) -> Self {
        let mut facts = self.clone();
        facts.conjuncts += 1;
        facts
            .ins
            .push((slot, values.into_iter().map(Member::Value).collect()));
        facts
    }

    /// The facts of `filter` and the sort keys (`None` when one is not a plain column).
    pub(crate) fn new(
        filter: Option<&TypedExpr>,
        order: Option<Vec<(usize, Order)>>,
        limited: bool,
    ) -> Self {
        let mut facts = Self {
            order,
            limited,
            ..Self::default()
        };
        let Some(filter) = filter else {
            return facts;
        };
        for c in conjuncts(filter) {
            facts.conjuncts += 1;
            if let Some((slot, op, v)) = column_cmp(c) {
                facts.cmps.push((slot, op, v.clone()));
            } else if let TypedExpr::InSet {
                expr,
                values,
                negated: false,
            } = c
                && let TypedExpr::Column(b) = &**expr
                && b.depth == 0
                && !values.is_empty()
            {
                let members = values.values().iter().cloned().map(Member::Value);
                facts.ins.push((b.slot.0, members.collect()));
            } else if let TypedExpr::Or(..) = c
                && let Some(set) = or_of_equalities(c)
            {
                facts.ins.push(set);
            } else if let Some(f) = json_fact(c) {
                facts.json.push(f);
            }
        }
        facts
    }
}

/// The read a path resolved to.
pub(crate) enum Read {
    Full,
    Nothing,
    Points(Vec<Value>),
    Pk(KeyRange, IndexKeep),
    Index(IndexId, Vec<KeyRange>, IndexKeep),
    Bitmap(BitmapScan),
    /// Rows by id, ascending, the candidates of the JSON-path indexes named.
    Rows(Vec<RowId>, Vec<IndexId>),
}

/// One key over index columns `cols` (the primary key's or an ordered index's), as the
/// conjuncts bind it: equalities on a prefix, then an `IN` set or bounds on the next column
/// (after an `IN` set, bounds on the column after it).
struct KeyUse<'f> {
    eq: Vec<&'f TypedExpr>,
    lead_in: Option<&'f [Member]>,
    lower: Option<(&'f TypedExpr, bool)>,
    upper: Option<(&'f TypedExpr, bool)>,
    /// How many conjuncts the key answers.
    answered: usize,
    /// Whether the read in key order gives the order of the sort's leading keys:
    /// `Some(reverse)`, with the number of key columns after the fixed ones (the equalities
    /// and an `IN` set, one value per range) those keys name.
    order: Option<(bool, usize)>,
}

/// The slots of key columns `cols`, or `None` when one is not a live column or the key holds
/// a column whose order or equality the key's encoding does not follow (`Float64`).
fn key_slots(def: &TableDef, slots: &[ColumnId], cols: &[ColumnId]) -> Option<Vec<usize>> {
    cols.iter()
        .map(|c| {
            let dt = def.columns.get(c.index())?.data_type;
            if dt == DataType::Float64 {
                return None;
            }
            slots.iter().position(|s| s == c)
        })
        .collect()
}

fn key_use<'f>(facts: &'f Facts, key: &[usize], icols: &[IndexColumn]) -> KeyUse<'f> {
    let mut u = KeyUse {
        eq: Vec::new(),
        lead_in: None,
        lower: None,
        upper: None,
        answered: 0,
        order: None,
    };
    let mut next = None;
    for (pos, slot) in key.iter().enumerate() {
        if let Some((_, _, v)) = facts
            .cmps
            .iter()
            .find(|(s, op, _)| s == slot && *op == CmpOp::Eq)
        {
            u.eq.push(v);
            u.answered += 1;
            continue;
        }
        next = Some(pos);
        break;
    }
    if let Some(mut pos) = next {
        if let Some((_, values)) = facts.ins.iter().find(|(s, _)| *s == key[pos]) {
            u.lead_in = Some(values);
            u.answered += 1;
            pos += 1;
        }
        if let Some(&slot) = key.get(pos) {
            for (s, op, v) in &facts.cmps {
                if *s != slot {
                    continue;
                }
                let (side, incl) = match op {
                    CmpOp::Gt => (&mut u.lower, false),
                    CmpOp::Ge => (&mut u.lower, true),
                    CmpOp::Lt => (&mut u.upper, false),
                    CmpOp::Le => (&mut u.upper, true),
                    _ => continue,
                };
                if side.is_none() {
                    *side = Some((v, incl));
                    u.answered += 1;
                }
            }
        }
    }
    let bounded = u.lower.is_some() || u.upper.is_some();
    u.order = key_order(facts, key, icols, u.fixed(), bounded);
    u
}

impl KeyUse<'_> {
    /// The key columns each range of the read pins: the equalities, and an `IN` set's.
    fn fixed(&self) -> usize {
        self.eq.len() + usize::from(self.lead_in.is_some())
    }
}

/// Whether reading the key from position `m` on gives the order of the sort's leading keys
/// (at least one), and in which direction; sort keys on columns the equalities pin are
/// skipped. `bounded`: a range bounds the column at `m`.
fn key_order(
    facts: &Facts,
    key: &[usize],
    icols: &[IndexColumn],
    m: usize,
    bounded: bool,
) -> Option<(bool, usize)> {
    let order = facts.order.as_ref()?;
    let mut next = m;
    let mut reverse = None;
    for (slot, o) in order {
        if key[..m].contains(slot) {
            continue;
        }
        if key.get(next) != Some(slot) {
            // The keys after are left to the sort, which reads ties on these.
            break;
        }
        let col = &icols[next];
        // Read forward, an ascending column gives `ASC NULLS FIRST` and a descending one
        // `DESC NULLS LAST`; read backward, the reverse of each.
        // A bound on the column leaves its NULLs out, wherever the sort places them.
        let exact = matches!(o, Order::Asc | Order::Desc) || (bounded && next == m);
        if !exact && col.nullable {
            return None;
        }
        let r = o.is_desc() != col.desc;
        if *reverse.get_or_insert(r) != r {
            return None;
        }
        next += 1;
    }
    (next > m).then(|| (reverse.unwrap_or(false), next - m))
}

/// What a key expression gives for a key column of type `dt`.
enum KeyValue {
    Value(Value),
    /// `NULL`: no key equals it.
    Null,
    /// A value the column's type does not hold: the comparison decides, so the path is not
    /// taken.
    Foreign,
}

fn key_value(e: &TypedExpr, dt: DataType, env: &Env<'_>) -> Result<KeyValue> {
    let v = eval_row(e, &[], &[], env)?;
    Ok(if v == Value::Null {
        KeyValue::Null
    } else if dt.admits(&v) {
        KeyValue::Value(v)
    } else {
        KeyValue::Foreign
    })
}

/// A resolved key part, or `Err(read)`: `Some(Nothing)` when no row matches, `None` when the
/// path is not taken.
type Resolved<T> = std::result::Result<T, Option<Read>>;

/// The values of `exprs` for columns of types `dts`; `Err(read)` when the path reads nothing
/// or is not taken.
fn key_values(
    exprs: &[&TypedExpr],
    dts: impl Iterator<Item = DataType>,
    env: &Env<'_>,
) -> Result<Resolved<Vec<Value>>> {
    let mut out = Vec::with_capacity(exprs.len());
    for (e, dt) in exprs.iter().zip(dts) {
        match key_value(e, dt, env)? {
            KeyValue::Value(v) => out.push(v),
            KeyValue::Null => return Ok(Err(Some(Read::Nothing))),
            KeyValue::Foreign => return Ok(Err(None)),
        }
    }
    Ok(Ok(out))
}

/// A bound of the key's next column: `Ok(None)` unbounded, `Err(..)` as [`key_values`].
fn bound_value(
    b: Option<(&TypedExpr, bool)>,
    dt: DataType,
    env: &Env<'_>,
) -> Result<Resolved<Option<(Value, bool)>>> {
    let Some((e, incl)) = b else {
        return Ok(Ok(None));
    };
    Ok(match key_value(e, dt, env)? {
        KeyValue::Value(v) => Ok(Some((v, incl))),
        KeyValue::Null => Err(Some(Read::Nothing)),
        KeyValue::Foreign => Err(None),
    })
}

/// The values of an `IN` set for a key column of type `dt`, sorted and distinct, `NULL`s
/// dropped; `None` when one is of another type (the filter decides).
fn member_values(members: &[Member], dt: DataType, env: &Env<'_>) -> Result<Option<Vec<Value>>> {
    let mut out = Vec::with_capacity(members.len());
    for m in members {
        let v = match m {
            // A bare parameter is its value: nothing to evaluate.
            Member::Expr(e @ TypedExpr::Param { index, .. }) => {
                match env.params.get(index.wrapping_sub(1)) {
                    Some(v) => v.clone(),
                    None => eval_row(e, &[], &[], env)?,
                }
            }
            Member::Expr(e) => eval_row(e, &[], &[], env)?,
            Member::Value(v) => v.clone(),
        };
        if v == Value::Null {
            continue;
        }
        if !dt.admits(&v) {
            return Ok(None);
        }
        out.push(v);
    }
    if out.len() > 1 {
        out.sort();
        out.dedup();
    }
    Ok(Some(out))
}

fn bound_of(b: Option<&(Value, bool)>) -> Bound<&Value> {
    match b {
        None => Bound::Unbounded,
        Some((v, true)) => Bound::Included(v),
        Some((v, false)) => Bound::Excluded(v),
    }
}

/// The table the scan reads, as the path chooser sees it.
pub(crate) struct Target<'a> {
    pub def: &'a TableDef,
    pub slots: &'a [ColumnId],
    /// Columns the scan reads.
    pub read_cols: usize,
    /// Its primary key, as [`PkKey::of`] gives it.
    pub pk: Option<&'a PkKey>,
}

/// A table's primary key as the key read uses it: the key columns' slots, index columns and
/// types.
#[derive(Clone, Debug)]
pub(crate) struct PkKey {
    slots: Vec<usize>,
    icols: Vec<IndexColumn>,
    dts: Vec<DataType>,
}

impl PkKey {
    /// The key of `def` read through `slots`, or `None` when it has none a key read uses.
    pub(crate) fn of(def: &TableDef, slots: &[ColumnId]) -> Option<Self> {
        if def.primary_key.is_empty() {
            return None;
        }
        let key = key_slots(def, slots, &def.primary_key)?;
        let icols: Vec<IndexColumn> = def
            .primary_key
            .iter()
            .map(|c| IndexColumn::of(def, *c))
            .collect();
        let dts = icols.iter().map(|c| c.data_type).collect();
        Some(Self {
            slots: key,
            icols,
            dts,
        })
    }
}

/// The cheapest read of the table for `facts`, at the snapshot of `storage` and the
/// parameter values of `env`. `keep` is the number of rows the limit and offset take, when
/// known. With it, whether the read answers every conjunct of the filter: each row it hands
/// out satisfies them all, so the filter need not run.
pub(crate) fn choose(
    facts: &Facts,
    t: &Target<'_>,
    keep: Option<usize>,
    env: &Env<'_>,
    storage: &dyn Storage,
) -> Result<(Read, bool)> {
    let def = t.def;
    // Primary key: points of the whole key, or nothing, need no price.
    let mut pk = None;
    if let Some(key) = t.pk {
        let u = key_use(facts, &key.slots, &key.icols);
        // The conjuncts the key read answers: rows in a range of key-encoded values satisfy
        // the comparisons that bound it (Float64 keys have no `PkKey`).
        let answered = match u.lead_in {
            Some(_) if u.eq.is_empty() && key.dts.len() == 1 => 1,
            Some(_) => usize::MAX,
            None => u.eq.len() + usize::from(u.lower.is_some()) + usize::from(u.upper.is_some()),
        };
        let exact = answered == facts.conjuncts;
        if let Some(read) = pk_read(def, &u, &key.dts, facts, keep, env)? {
            if matches!(read, Read::Points(_) | Read::Nothing) || u.eq.len() == key.dts.len() {
                return Ok((read, exact));
            }
            pk = Some((read, exact, u));
        }
    }
    // Without an estimate, a table is assumed large enough that a key read pays.
    let rows = storage.table_rows_estimate(def.id).unwrap_or(ASSUMED_ROWS);
    let price = |entries: u64, answered: usize| {
        let c = estimate_ordered_vs_scan(OrderedCostInput {
            storage: def.storage,
            rows,
            candidates: entries.min(rows),
            scan_cols: t.read_cols,
            fetch_cols: t.read_cols,
            filter_conjuncts: facts.conjuncts,
            residual_conjuncts: facts.conjuncts - answered,
            count_only: false,
        });
        (c.bitmap, c.scan)
    };
    let (_, full) = price(0, 0);
    let mut best = (full, Read::Full, false);

    if let Some((read, exact, u)) = pk {
        let entries = match &read {
            Read::Pk(_, IndexKeep::First { n, .. } | IndexKeep::Last { n, .. }) => *n as u64,
            // No estimate of a key range: a share of the table by how much of the key the
            // conjuncts bind.
            _ => {
                let bounds = usize::from(u.lower.is_some()) + usize::from(u.upper.is_some());
                if u.eq.is_empty() {
                    rows / (2 * bounds as u64).max(1)
                } else {
                    rows / 100
                }
            }
        };
        // A key read walks the table in key order: a share of the scan's cost.
        #[allow(clippy::cast_precision_loss)]
        let cost = full * (entries as f64 / rows.max(1) as f64);
        if cost <= best.0 {
            best = (cost, read, exact);
        }
    }

    let indexes = storage.indexes_of(def.id);
    match bitmap_read(facts, t, &indexes, env, storage)? {
        Some(Err(read)) => return Ok((read, false)),
        Some(Ok((scan, cost))) if cost < best.0 => {
            best = (cost, Read::Bitmap(scan), false);
        }
        _ => {}
    }
    match json_read(facts, t, &indexes, rows, env, storage)? {
        Some(Err(read)) => return Ok((read, false)),
        Some(Ok(((ids, used, exact), cost))) if cost < best.0 => {
            best = (cost, Read::Rows(ids, used), exact);
        }
        _ => {}
    }

    // Ordered indexes.
    for idx in indexes {
        let IndexKind::Ordered { columns, .. } = &idx.kind else {
            continue;
        };
        if !storage.index_readable(idx.id) {
            continue;
        }
        let Some(key) = key_slots(def, t.slots, columns) else {
            continue;
        };
        let icols = idx.ordered_index_columns(def);
        let u = key_use(facts, &key, &icols);
        let Some((ranges, keep_rows)) = index_ranges(&icols, &u, facts, keep, env)? else {
            continue;
        };
        let Some(ranges) = ranges else {
            return Ok((Read::Nothing, false));
        };
        let mut entries = 0u64;
        for r in &ranges {
            // The estimate counts whole blocks of entries: below `RANGE_ESTIMATE_MIN_ENTRIES`
            // it says nothing, and a range without one is taken as one entry.
            let e = storage
                .index_range_estimate(idx.id, r)
                .filter(|e| *e >= RANGE_ESTIMATE_MIN_ENTRIES)
                .unwrap_or(1);
            entries = entries.saturating_add(e);
        }
        let keep_rule = match keep_rows {
            Some((n, reverse, tie)) => {
                // Each range keeps `n`.
                entries = entries.min((n as u64).saturating_mul(ranges.len() as u64));
                if reverse {
                    IndexKeep::Last { n, tie }
                } else {
                    IndexKeep::First { n, tie }
                }
            }
            None => IndexKeep::All,
        };
        let (cost, _) = price(entries, u.answered);
        if cost < best.0 {
            // The ranges hold keys of values the columns' types admit, so the entries in them
            // satisfy every comparison that bounds them (no `Float64` key: its equality is
            // not the encoding's); an index entry is never `NULL` where a comparison bound it.
            let bounded = usize::from(u.lower.is_some() || u.upper.is_some());
            let exact = u.answered == facts.conjuncts
                && icols
                    .iter()
                    .take(u.fixed() + bounded)
                    .all(|c| c.data_type.is_key_type() && c.data_type != DataType::Float64);
            best = (cost, Read::Index(idx.id, ranges, keep_rule), exact);
        }
    }
    Ok((best.1, best.2))
}

/// The bitmap scan of every equality and `IN` set on a column a bitmap index holds unbanded
/// (their intersection) and its cost on the full scan's scale; `Err(Nothing)` when one of
/// them matches nothing, `None` when there is none or no index of them covers the snapshot.
fn bitmap_read(
    facts: &Facts,
    t: &Target<'_>,
    indexes: &[rizzdb_core::IndexDef],
    env: &Env<'_>,
    storage: &dyn Storage,
) -> Result<Option<std::result::Result<(BitmapScan, f64), Read>>> {
    let def = t.def;
    let position = |slot: usize| {
        let col = *t.slots.get(slot)?;
        if def.columns[col.index()].data_type == DataType::Float64 {
            return None;
        }
        indexes
            .iter()
            .filter_map(|i| {
                let p = i
                    .bitmap_positions()
                    .iter()
                    .position(|b| b.column == col && b.bands.is_none())?;
                Some((i.id, u8::try_from(p).ok()?))
            })
            .min()
    };
    let mut conds = Vec::new();
    let mut estimate: Option<(u64, u64)> = None;
    let eqs = facts
        .cmps
        .iter()
        .filter(|(_, op, _)| *op == CmpOp::Eq)
        .map(|(slot, _, v)| (*slot, Members::One(v)));
    let sets = facts.ins.iter().map(|(slot, m)| (*slot, Members::Set(m)));
    for (slot, members) in eqs.chain(sets) {
        let Some((index, pos)) = position(slot) else {
            continue;
        };
        let dt = def.columns[t.slots[slot].index()].data_type;
        let values = match members {
            Members::One(e) => match key_value(e, dt, env)? {
                KeyValue::Value(v) => vec![v],
                KeyValue::Null => return Ok(Some(Err(Read::Nothing))),
                KeyValue::Foreign => continue,
            },
            Members::Set(m) => match member_values(m, dt, env)? {
                Some(v) if v.is_empty() => return Ok(Some(Err(Read::Nothing))),
                Some(v) => v,
                None => continue,
            },
        };
        let cond = FacetSelect::new(index, pos, values);
        let one = BitmapScan {
            table: def.id,
            conds: vec![cond.clone()],
        };
        if let Some(e) = storage.bitmap_estimate(&one) {
            estimate = Some(match estimate {
                None => (e.candidates, e.rows),
                Some((c, r)) => (c.min(e.candidates), r.min(e.rows)),
            });
            conds.push(cond);
        }
    }
    let Some((candidates, rows)) = estimate else {
        return Ok(None);
    };
    let c = estimate_bitmap_vs_scan(BitmapCostInput {
        storage: def.storage,
        rows,
        candidates,
        scan_cols: t.read_cols,
        fetch_cols: t.read_cols,
        filter_conjuncts: facts.conjuncts,
        residual_conjuncts: facts.conjuncts.saturating_sub(conds.len()),
        is_facet_fetch: false,
    });
    if c.bitmap > c.scan {
        return Ok(None);
    }
    Ok(Some(Ok((
        BitmapScan {
            table: def.id,
            conds,
        },
        c.bitmap,
    ))))
}

/// A read with its cost on the full scan's scale.
type Priced<T> = (T, f64);

/// The rows a JSON-path read gives, and whether they pass every conjunct.
type JsonRows = (Vec<RowId>, Vec<IndexId>, bool);

/// The rows the JSON-path bitmap indexes give for the JSON-path tests (the intersection over
/// the indexes) and their cost on the full scan's scale; `Err(Nothing)` when a test matches
/// nothing, `None` when no index answers a test or the scan is cheaper. A test whose value is
/// of another type than the path's is left to the filter.
fn json_read(
    facts: &Facts,
    t: &Target<'_>,
    indexes: &[rizzdb_core::IndexDef],
    rows: u64,
    env: &Env<'_>,
    storage: &dyn Storage,
) -> Result<Option<std::result::Result<Priced<JsonRows>, Read>>> {
    if facts.json.is_empty() {
        return Ok(None);
    }
    let mut set: Option<Candidates> = None;
    // The tests an index answered (two indexes may answer the same one).
    let mut answered = vec![false; facts.json.len()];
    let mut used = Vec::new();
    for idx in indexes {
        let Some(col) = idx.json_bitmap_column() else {
            continue;
        };
        let mut ranges: Vec<(&str, DataType, ValueRange)> = Vec::new();
        let mut sets: Vec<(&str, Vec<Value>)> = Vec::new();
        let mut asked = Vec::new();
        for (k, f) in facts.json.iter().enumerate() {
            if t.slots.get(f.slot) != Some(&col) {
                continue;
            }
            match &f.test {
                JsonTest::Cmp(op, e) => match key_value(e, f.target, env)? {
                    KeyValue::Value(v) => {
                        let Some((lower, upper)) = bounds(*op, v) else {
                            continue;
                        };
                        let range = ValueRange {
                            column: col,
                            lower,
                            upper,
                        };
                        ranges.push((&f.path, f.target, range));
                        asked.push(k);
                    }
                    KeyValue::Null => return Ok(Some(Err(Read::Nothing))),
                    KeyValue::Foreign => {}
                },
                JsonTest::In(m) => match member_values(m, f.target, env)? {
                    Some(v) if v.is_empty() => return Ok(Some(Err(Read::Nothing))),
                    Some(v) => {
                        sets.push((&f.path, v));
                        asked.push(k);
                    }
                    None => {}
                },
            }
        }
        let preds: Vec<JsonBitmapPred<'_>> = ranges
            .iter()
            .map(|(path, target_type, range)| JsonBitmapPred::Range {
                path,
                target_type: *target_type,
                range,
            })
            .chain(
                sets.iter()
                    .map(|(path, values)| JsonBitmapPred::Values { path, values }),
            )
            .collect();
        if preds.is_empty() {
            continue;
        }
        // An index that does not answer (not covering the snapshot) leaves the tests to
        // another path.
        if let Ok(s) = storage.json_bitmap(idx.id, &preds) {
            used.push(idx.id);
            for k in &asked {
                answered[*k] = true;
            }
            set = Some(match set {
                Some(prev) => prev.and(&s),
                None => s,
            });
        }
    }
    let answered = answered.iter().filter(|a| **a).count();
    let Some(set) = set else {
        return Ok(None);
    };
    if set.is_empty() {
        return Ok(Some(Err(Read::Nothing)));
    }
    let c = estimate_bitmap_vs_scan(BitmapCostInput {
        storage: t.def.storage,
        rows,
        candidates: set.len(),
        scan_cols: t.read_cols,
        fetch_cols: t.read_cols,
        filter_conjuncts: facts.conjuncts,
        residual_conjuncts: facts.conjuncts.saturating_sub(answered),
        is_facet_fetch: false,
    });
    if c.bitmap > c.scan {
        return Ok(None);
    }
    // An index that answers a test holds exactly the rows that pass it.
    let exact = answered == facts.conjuncts;
    Ok(Some(Ok((
        (set.iter().map(RowId::new).collect(), used, exact),
        c.bitmap,
    ))))
}

/// The values of one bitmap condition, before they are resolved.
enum Members<'f> {
    One(&'f TypedExpr),
    Set(&'f [Member]),
}

/// The keep rule of an ordered read: `(n, reverse, tie columns)` when the read's order is
/// the sort's, every conjunct is answered and a limit is known.
fn keep_of(
    u: &KeyUse<'_>,
    facts: &Facts,
    keep: Option<usize>,
) -> Option<(usize, bool, Range<usize>)> {
    let (reverse, k) = u.order?;
    let n = keep?;
    (facts.limited && u.answered == facts.conjuncts && k > 0)
        .then(|| (n, reverse, u.fixed()..u.fixed() + k))
}

/// The primary-key read of `u`, `None` when the key is not usable.
fn pk_read(
    def: &TableDef,
    u: &KeyUse<'_>,
    dts: &[DataType],
    facts: &Facts,
    keep: Option<usize>,
    env: &Env<'_>,
) -> Result<Option<Read>> {
    let m = u.eq.len();
    let eq = match key_values(&u.eq, dts.iter().copied(), env)? {
        Ok(v) => v,
        Err(r) => return Ok(r),
    };
    if m == dts.len() {
        return Ok(Some(if m == 1 {
            Read::Points(eq)
        } else {
            range_read(KeyRange::from_values(
                def,
                Bound::Included(&eq),
                Bound::Included(&eq),
            )?)
        }));
    }
    if let Some(members) = u.lead_in {
        if m == 0 && dts.len() == 1 {
            let Some(points) = member_values(members, dts[0], env)? else {
                return Ok(None);
            };
            return Ok(Some(if points.is_empty() {
                Read::Nothing
            } else {
                Read::Points(points)
            }));
        }
        if m == 0 {
            return Ok(None);
        }
        // The equalities' prefix; the set and what follows it are left to the filter.
        return Ok(Some(range_read(KeyRange::from_values(
            def,
            Bound::Included(&eq),
            Bound::Included(&eq),
        )?)));
    }
    let lower = match bound_value(u.lower, dts[m], env)? {
        Ok(b) => b,
        Err(r) => return Ok(r),
    };
    let upper = match bound_value(u.upper, dts[m], env)? {
        Ok(b) => b,
        Err(r) => return Ok(r),
    };
    let keep_rule = keep_of(u, facts, keep);
    if m == 0 && lower.is_none() && upper.is_none() && keep_rule.is_none() {
        return Ok(None);
    }
    let with = |b: Option<(Value, bool)>| -> Bound<Vec<Value>> {
        let mut p = eq.clone();
        match b {
            None if eq.is_empty() => Bound::Unbounded,
            None => Bound::Included(p),
            Some((v, incl)) => {
                p.push(v);
                if incl {
                    Bound::Included(p)
                } else {
                    Bound::Excluded(p)
                }
            }
        }
    };
    let (lo, hi) = (with(lower), with(upper));
    let range = KeyRange::from_values(def, as_slices(&lo), as_slices(&hi))?;
    if range.is_empty() {
        return Ok(Some(Read::Nothing));
    }
    let keep_rule = match keep_rule {
        Some((n, true, tie)) => IndexKeep::Last { n, tie },
        Some((n, false, tie)) => IndexKeep::First { n, tie },
        None => IndexKeep::All,
    };
    Ok(Some(Read::Pk(range, keep_rule)))
}

fn range_read(range: KeyRange) -> Read {
    if range.is_empty() {
        Read::Nothing
    } else {
        Read::Pk(range, IndexKeep::All)
    }
}

fn as_slices(b: &Bound<Vec<Value>>) -> Bound<&[Value]> {
    match b {
        Bound::Included(v) => Bound::Included(v.as_slice()),
        Bound::Excluded(v) => Bound::Excluded(v.as_slice()),
        Bound::Unbounded => Bound::Unbounded,
    }
}

type IndexRead = (Option<Vec<KeyRange>>, Option<(usize, bool, Range<usize>)>);

/// The ranges of ordered index `idx` for `u` (`Some(None)`: nothing matches) and its keep
/// rule; `None` when the index is not usable.
fn index_ranges(
    icols: &[IndexColumn],
    u: &KeyUse<'_>,
    facts: &Facts,
    keep: Option<usize>,
    env: &Env<'_>,
) -> Result<Option<IndexRead>> {
    let dts: Vec<DataType> = icols.iter().map(|c| c.data_type).collect();
    let m = u.eq.len();
    let eq = match key_values(&u.eq, dts.iter().copied(), env)? {
        Ok(v) => v,
        Err(Some(_)) => return Ok(Some((None, None))),
        Err(None) => return Ok(None),
    };
    if let Some(members) = u.lead_in {
        let Some(values) = member_values(members, dts[m], env)? else {
            return Ok(None);
        };
        if values.is_empty() {
            return Ok(Some((None, None)));
        }
        // Bounds on the column after the set's, and a cut of each range.
        let (lower, upper) = match dts.get(m + 1) {
            Some(dt) => {
                let lower = match bound_value(u.lower, *dt, env)? {
                    Ok(b) => b,
                    Err(Some(_)) => return Ok(Some((None, None))),
                    Err(None) => return Ok(None),
                };
                let upper = match bound_value(u.upper, *dt, env)? {
                    Ok(b) => b,
                    Err(Some(_)) => return Ok(Some((None, None))),
                    Err(None) => return Ok(None),
                };
                (lower, upper)
            }
            None => (None, None),
        };
        let mut ranges = Vec::with_capacity(values.len());
        for v in values {
            let mut p = eq.clone();
            p.push(v);
            let range = if lower.is_some() || upper.is_some() {
                KeyRange::index(
                    icols,
                    &p,
                    bound_of(lower.as_ref()),
                    bound_of(upper.as_ref()),
                )?
            } else {
                KeyRange::index_prefix(icols, &p)?
            };
            if !range.is_empty() {
                ranges.push(range);
            }
        }
        if ranges.is_empty() {
            return Ok(Some((None, None)));
        }
        return Ok(Some((Some(ranges), keep_of(u, facts, keep))));
    }
    let keep_rule = keep_of(u, facts, keep);
    let bounded = m < dts.len() && (u.lower.is_some() || u.upper.is_some());
    if m == 0 && !bounded && keep_rule.is_none() {
        return Ok(None);
    }
    let range = if bounded {
        let lower = match bound_value(u.lower, dts[m], env)? {
            Ok(b) => b,
            Err(Some(_)) => return Ok(Some((None, None))),
            Err(None) => return Ok(None),
        };
        let upper = match bound_value(u.upper, dts[m], env)? {
            Ok(b) => b,
            Err(Some(_)) => return Ok(Some((None, None))),
            Err(None) => return Ok(None),
        };
        KeyRange::index(
            icols,
            &eq,
            bound_of(lower.as_ref()),
            bound_of(upper.as_ref()),
        )?
    } else {
        KeyRange::index_prefix(icols, &eq)?
    };
    if range.is_empty() {
        return Ok(Some((None, None)));
    }
    Ok(Some((Some(vec![range]), keep_rule)))
}
