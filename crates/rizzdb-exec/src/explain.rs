//! `EXPLAIN` text of a plan (docs/internals/query-execution.md): one line per operator, a child two spaces deeper than
//! its parent. A table's read is the one the plan would run with the statement's parameter
//! values; a read the old engine also had keeps its line (`RowPointLookup`, `RowRangeScan`,
//! `OrderedIndex`, `BitmapScan`, `JsonBitmapScan`), a whole-table read, which reads the columns the plan names, is `TableColumnsScan`.

use std::ops::Bound;

use rizzdb_core::{IndexDef, Key, TableDef, Value};
use rizzdb_sql::TypedExpr;
use rizzdb_txn::IndexKeep;

use crate::access::Read;

/// The lines of a plan being explained.
#[derive(Default)]
pub(crate) struct Lines {
    out: Vec<String>,
    depth: usize,
}

impl Lines {
    pub(crate) fn push(&mut self, line: impl AsRef<str>) {
        self.out
            .push(format!("{}{}", "  ".repeat(self.depth), line.as_ref()));
    }

    /// Runs `f` with the lines it pushes one level deeper.
    pub(crate) fn nest<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> R {
        self.depth += 1;
        let out = f(self);
        self.depth -= 1;
        out
    }

    pub(crate) fn text(&self) -> String {
        self.out.join("\n")
    }

    /// The first line that names a table read, else the first line (the statement's
    /// `SqlQueryStats::plan`).
    pub(crate) fn read_line(&self) -> String {
        const READS: [&str; 13] = [
            "RowPointLookup",
            "RowRangeScan",
            "OrderedIndex",
            "BitmapScan",
            "JsonBitmapScan",
            "BitmapFacetAggregate",
            "JsonBitmapFacetAggregate",
            "BitmapLiveCount",
            "BandedBitmapCount",
            "PreAggJoin",
            "TableColumnsScan",
            "FtsIndexScan",
            "Empty",
        ];
        self.out
            .iter()
            .map(|l| l.trim_start())
            .find(|l| READS.iter().any(|r| l.starts_with(r)))
            .or_else(|| self.out.first().map(String::as_str))
            .unwrap_or_default()
            .to_owned()
    }
}

/// Values shown before a list is cut.
const SHOWN: usize = 8;

fn values_text(values: &[Value]) -> String {
    let shown: Vec<String> = values.iter().take(SHOWN).map(Value::literal_text).collect();
    match values.len().saturating_sub(SHOWN) {
        0 => shown.join(", "),
        n => format!("{}, ... {n} more", shown.join(", ")),
    }
}

/// `e` as `EXPLAIN` prints it, a local column by `name` of its slot.
pub(crate) fn expr(e: &TypedExpr, name: &dyn Fn(usize) -> String) -> String {
    let x = |e: &TypedExpr| expr(e, name);
    match e {
        TypedExpr::Column(b) if b.depth == 0 => name(b.slot.0),
        TypedExpr::Column(b) => format!("outer.${}", b.slot.0),
        TypedExpr::UnresolvedColumn(c) => c.column.clone(),
        TypedExpr::Literal(v, _) => v.literal_text(),
        TypedExpr::Param { index, .. } => format!("${index}"),
        TypedExpr::Cast { expr, target } => {
            format!("CAST({} AS {})", x(expr), target.display_sql())
        }
        TypedExpr::Neg { expr, .. } => format!("(-{})", x(expr)),
        TypedExpr::BinOp { op, lhs, rhs, .. } => {
            let op = match op {
                rizzdb_sql::SqlArithOp::Add => "+",
                rizzdb_sql::SqlArithOp::Sub => "-",
                rizzdb_sql::SqlArithOp::Mul => "*",
                rizzdb_sql::SqlArithOp::Div => "/",
                rizzdb_sql::SqlArithOp::Mod => "%",
            };
            format!("({} {op} {})", x(lhs), x(rhs))
        }
        TypedExpr::Cmp { op, lhs, rhs } => format!("({} {} {})", x(lhs), op.symbol(), x(rhs)),
        TypedExpr::And(a, b) => format!("({} AND {})", x(a), x(b)),
        TypedExpr::Or(a, b) => format!("({} OR {})", x(a), x(b)),
        TypedExpr::Not(a) => format!("(NOT {})", x(a)),
        TypedExpr::IsNull(a) => format!("({} IS NULL)", x(a)),
        TypedExpr::Like {
            expr,
            pattern,
            negated,
        } => {
            let op = if *negated { "NOT LIKE" } else { "LIKE" };
            format!("({} {op} {})", x(expr), x(pattern))
        }
        TypedExpr::InSet {
            expr,
            values,
            negated,
        } => {
            let mut v = values.values().to_vec();
            v.sort();
            let op = if *negated { "NOT IN" } else { "IN" };
            let list = if v.len() > SHOWN {
                let shown: Vec<String> = v.iter().take(SHOWN).map(Value::literal_text).collect();
                format!("{}, ... {} values", shown.join(", "), v.len())
            } else {
                values_text(&v)
            };
            format!("({} {op} ({list}))", x(expr))
        }
        TypedExpr::Case {
            operand,
            branches,
            else_expr,
            ..
        } => {
            let mut s = String::from("CASE");
            if let Some(o) = operand {
                s.push_str(&format!(" {}", x(o)));
            }
            for (w, t) in branches {
                s.push_str(&format!(" WHEN {} THEN {}", x(w), x(t)));
            }
            if let Some(e) = else_expr {
                s.push_str(&format!(" ELSE {}", x(e)));
            }
            s.push_str(" END");
            s
        }
        TypedExpr::Func { name: f, args, .. } => {
            let args: Vec<String> = args.iter().map(x).collect();
            format!("{f}({})", args.join(", "))
        }
        TypedExpr::Agg {
            func,
            arg,
            delim,
            order_by,
            filter,
            ..
        } => {
            let f = format!("{func:?}").to_uppercase();
            let mut inner = match (arg, delim) {
                (Some(a), Some(d)) => format!("{}, {}", x(a), x(d)),
                (Some(a), None) => x(a),
                (None, _) => "*".to_owned(),
            };
            if let Some(obs) = order_by
                && !obs.is_empty()
            {
                let o: Vec<String> = obs
                    .iter()
                    .map(|ob| {
                        if ob.order.is_desc() {
                            format!("{} DESC", x(&ob.expr))
                        } else {
                            x(&ob.expr)
                        }
                    })
                    .collect();
                inner.push_str(&format!(" ORDER BY {}", o.join(", ")));
            }
            let base = format!("{f}({inner})");
            match filter {
                Some(flt) => format!("{base} FILTER (WHERE {})", x(flt)),
                None => base,
            }
        }
        TypedExpr::Window {
            func,
            args,
            filter,
            over,
            ..
        } => {
            let f = func.display_name().to_uppercase();
            let mut s = if args.is_empty() && matches!(func, rizzdb_sql::WindowFunc::Agg(_)) {
                format!("{f}(*)")
            } else {
                let a: Vec<String> = args.iter().map(x).collect();
                format!("{f}({})", a.join(", "))
            };
            if let Some(flt) = filter {
                s.push_str(&format!(" FILTER (WHERE {})", x(flt)));
            }
            let mut clauses = Vec::new();
            if !over.partition_by.is_empty() {
                let p: Vec<String> = over.partition_by.iter().map(x).collect();
                clauses.push(format!("PARTITION BY {}", p.join(", ")));
            }
            if !over.order_by.is_empty() {
                let o: Vec<String> = over
                    .order_by
                    .iter()
                    .map(|ob| {
                        if ob.order.is_desc() {
                            format!("{} DESC", x(&ob.expr))
                        } else {
                            x(&ob.expr)
                        }
                    })
                    .collect();
                clauses.push(format!("ORDER BY {}", o.join(", ")));
            }
            s.push_str(&format!(" OVER ({})", clauses.join(" ")));
            s
        }
        TypedExpr::Exists { negated, .. } => if *negated {
            "NOT EXISTS (subquery)"
        } else {
            "EXISTS (subquery)"
        }
        .to_owned(),
        TypedExpr::InSubquery { expr, negated, .. } => {
            let op = if *negated { "NOT IN" } else { "IN" };
            format!("({} {op} (subquery))", x(expr))
        }
        TypedExpr::RowCompare { op, lhs, rhs } => {
            let l: Vec<String> = lhs.iter().map(x).collect();
            let r: Vec<String> = rhs.iter().map(x).collect();
            format!(
                "(ROW({}) {} ROW({}))",
                l.join(", "),
                op.symbol(),
                r.join(", ")
            )
        }
        TypedExpr::RowInList { lhs, rows, negated } => {
            let op = if *negated { "NOT IN" } else { "IN" };
            let l: Vec<String> = lhs.iter().map(x).collect();
            let list = if rows.len() > SHOWN {
                let shown: Vec<String> = rows
                    .iter()
                    .take(SHOWN)
                    .map(|r| format!("ROW({})", r.iter().map(x).collect::<Vec<_>>().join(", ")))
                    .collect();
                format!("{}, ... {} rows", shown.join(", "), rows.len())
            } else {
                rows.iter()
                    .map(|r| format!("ROW({})", r.iter().map(x).collect::<Vec<_>>().join(", ")))
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            format!("(ROW({}) {op} ({list}))", l.join(", "))
        }
        TypedExpr::RowInSet {
            exprs,
            values,
            negated,
        } => {
            let op = if *negated { "NOT IN" } else { "IN" };
            let l: Vec<String> = exprs.iter().map(x).collect();
            format!("(ROW({}) {op} ({} rows))", l.join(", "), values.len())
        }
        TypedExpr::RowInSubquery { exprs, negated, .. } => {
            let op = if *negated { "NOT IN" } else { "IN" };
            let l: Vec<String> = exprs.iter().map(x).collect();
            format!("(ROW({}) {op} (subquery))", l.join(", "))
        }
        TypedExpr::ScalarSubquery { .. } => "(subquery)".to_owned(),
        TypedExpr::ArraySubquery { .. } => "ARRAY(subquery)".to_owned(),
        TypedExpr::InitPlan { id, .. } => format!("$init_{}", id.0),
        TypedExpr::InitIn {
            id, expr, negated, ..
        } => {
            let op = if *negated { "NOT IN" } else { "IN" };
            format!("({} {op} ($init_{}))", x(expr), id.0)
        }
        TypedExpr::InitRowIn {
            id, exprs, negated, ..
        } => {
            let op = if *negated { "NOT IN" } else { "IN" };
            let l: Vec<String> = exprs.iter().map(x).collect();
            format!("(ROW({}) {op} ($init_{}))", l.join(", "), id.0)
        }
    }
}

fn keep_text(keep: &IndexKeep) -> Option<String> {
    match keep {
        IndexKeep::All => None,
        IndexKeep::First { n, .. } => Some(format!("first({n})")),
        IndexKeep::Last { n, .. } => Some(format!("last({n})")),
    }
}

/// How a read's key bounds decode to values.
struct Decode<'a>(&'a [rizzdb_core::IndexColumn]);

impl Decode<'_> {
    fn values(&self, k: &Key) -> Option<Vec<Value>> {
        k.decode_index_prefix(self.0)
    }
}

/// A key bound as the values it encodes.
fn bound_text(b: &Bound<Key>, decode: &Decode<'_>, lower: bool) -> String {
    let key = |k: &Key| {
        decode
            .values(k)
            .map_or_else(|| "…".to_owned(), |v| values_text(&v))
    };
    match (b, lower) {
        (Bound::Unbounded, true) => "(-∞".to_owned(),
        (Bound::Unbounded, false) => "+∞)".to_owned(),
        (Bound::Included(k), true) => format!("[{}", key(k)),
        (Bound::Excluded(k), true) => format!("({}", key(k)),
        (Bound::Included(k), false) => format!("{}]", key(k)),
        (Bound::Excluded(k), false) => format!("{})", key(k)),
    }
}

fn range_text(r: &rizzdb_core::KeyRange, decode: &Decode<'_>) -> String {
    // A prefix's range (`[p, succ(p))`) prints as the values it pins.
    if let (Bound::Included(l), Bound::Excluded(u)) = (&r.lower, &r.upper)
        && l.succ().as_ref() == Some(u)
    {
        let v = bound_text(&r.lower, decode, true);
        return format!("{v}, {}]", &v[1..]);
    }
    format!(
        "{}, {}",
        bound_text(&r.lower, decode, true),
        bound_text(&r.upper, decode, false)
    )
}

/// The line of the read `read` of table `def`, among its indexes `indexes`.
pub(crate) fn read(read: &Read, def: &TableDef, indexes: &[IndexDef]) -> String {
    let table = &def.name;
    let index_name = |id| {
        indexes
            .iter()
            .find(|i| i.id == id)
            .map_or_else(|| format!("#{id:?}"), |i| i.name.clone())
    };
    let index_cols = |id| {
        indexes
            .iter()
            .find(|i| i.id == id)
            .map(|i| i.ordered_index_columns(def))
            .unwrap_or_default()
    };
    match read {
        Read::Full => format!("TableColumnsScan {table}"),
        Read::Nothing => format!("Empty {table}"),
        Read::Points(keys) if keys.len() == 1 => {
            format!("RowPointLookup {table} key={}", keys[0].literal_text())
        }
        Read::Points(keys) => format!("RowPointLookup {table} keys=[{}]", values_text(keys)),
        Read::Index(id, ranges, keep) => {
            let cols = index_cols(*id);
            if def.primary_key_index == Some(*id) && ranges.len() == 1 {
                let keep = keep_text(keep).map_or_else(String::new, |k| format!(", keep={k}"));
                let range = range_text(&ranges[0], &Decode(&cols));
                return format!("RowRangeScan {table} range={range}{keep}");
            }
            let kind = if ranges.len() > 1 {
                "OrderedIndexIn"
            } else {
                "OrderedIndex"
            };
            let ranges: Vec<String> = ranges
                .iter()
                .map(|r| range_text(r, &Decode(&cols)))
                .collect();
            let keep = keep_text(keep).unwrap_or_else(|| "all".to_owned());
            format!(
                "{kind} {} range={} keep={keep}",
                index_name(*id),
                ranges.join(" ∪ ")
            )
        }
        Read::Stop(id, ranges, stop) => {
            let dir = if stop.reverse { "last" } else { "first" };
            let pre = match &stop.prefilter {
                Some(crate::access::Prefilter::Bitmap(scan, exact)) => format!(
                    ", prefilter={}{}",
                    bitmap_text(scan, &index_name),
                    if *exact { " exact" } else { "" }
                ),
                Some(crate::access::Prefilter::Rows(set, used, exact)) => {
                    let ex = if *exact { " exact" } else { "" };
                    if used.is_empty() {
                        format!(", prefilter=Rows candidates={}{ex}", set.len())
                    } else {
                        let names: Vec<String> = used.iter().map(|i| index_name(*i)).collect();
                        format!(
                            ", prefilter=JsonBitmap {} candidates={}{ex}",
                            names.join(" ∧ "),
                            set.len()
                        )
                    }
                }
                None => String::new(),
            };
            let cols = index_cols(*id);
            if def.primary_key_index == Some(*id) && ranges.len() == 1 {
                let range = range_text(&ranges[0], &Decode(&cols));
                return format!(
                    "RowRangeScan {table} range={range}, stop={dir}({}){pre}",
                    stop.n
                );
            }
            let kind = if ranges.len() > 1 {
                "OrderedIndexIn"
            } else {
                "OrderedIndex"
            };
            let ranges: Vec<String> = ranges
                .iter()
                .map(|r| range_text(r, &Decode(&cols)))
                .collect();
            format!(
                "{kind} {} range={} stop={dir}({}){pre}",
                index_name(*id),
                ranges.join(" ∪ "),
                stop.n
            )
        }
        Read::Bitmap(scan) => {
            format!("BitmapScan {table} {}", bitmap_text(scan, &index_name))
        }
        Read::Rows(ids, used) => {
            let names: Vec<String> = used.iter().map(|i| index_name(*i)).collect();
            format!(
                "JsonBitmapScan {} {table} candidates={}",
                names.join(" ∧ "),
                ids.len()
            )
        }
    }
}

/// The conditions of a bitmap scan, `idx[pos] in (..) ∧ ..`.
fn bitmap_text(
    scan: &rizzdb_txn::BitmapScan,
    index_name: &dyn Fn(rizzdb_core::IndexId) -> String,
) -> String {
    let conds: Vec<String> = scan
        .conds
        .iter()
        .map(|c| {
            format!(
                "{}[{}] in ({})",
                index_name(c.index),
                c.position,
                values_text(&c.values)
            )
        })
        .collect();
    conds.join(" ∧ ")
}

/// A scalar JSON-path read, `col.path:Type`.
pub(crate) fn json_path_text(p: &rizzdb_core::JsonPathProj, def: &TableDef) -> String {
    let col = &def.columns[p.column.index()].name;
    format!("{col}.{}:{:?}", p.path, p.target_type)
}

/// What the scan answers besides its read: its `LIKE` tests (with its value ranges),
/// ` pushdown=c in [lo, hi] AND c LIKE 'p' AND ..`, its JSON-path tests, ` json_filters=[col.path:Type, ..]`,
/// and its JSON-path reads, ` json_projs=[..]`.
pub(crate) fn pushdown(scan: &crate::storage::ScanFilters, def: &TableDef) -> String {
    let mut out = String::new();
    if !scan.text.is_empty() || !scan.ranges.is_empty() {
        out.push_str(&predicates(scan, def));
    }
    let path = |column: rizzdb_core::ColumnId, path: &str, target| {
        let p = rizzdb_core::JsonPathProj {
            column,
            path: path.to_owned(),
            target_type: target,
        };
        json_path_text(&p, def)
    };
    if !scan.json.is_empty() {
        let fs: Vec<String> = scan
            .json
            .iter()
            .map(|f| path(f.column, &f.path, f.target_type))
            .collect();
        out.push_str(&format!(" json_filters=[{}]", fs.join(", ")));
    }
    if !scan.projs.is_empty() {
        let ps: Vec<String> = scan.projs.iter().map(|p| json_path_text(p, def)).collect();
        out.push_str(&format!(" json_projs=[{}]", ps.join(", ")));
    }
    out
}

fn predicates(scan: &crate::storage::ScanFilters, def: &TableDef) -> String {
    let name = |c: rizzdb_core::ColumnId| def.columns[c.index()].name.clone();
    let mut preds: Vec<String> = scan
        .ranges
        .iter()
        .map(|r| {
            let lo = match &r.lower {
                std::ops::Bound::Included(v) => format!("[{}", v.literal_text()),
                std::ops::Bound::Excluded(v) => format!("({}", v.literal_text()),
                std::ops::Bound::Unbounded => "(-inf".to_owned(),
            };
            let hi = match &r.upper {
                std::ops::Bound::Included(v) => format!("{}]", v.literal_text()),
                std::ops::Bound::Excluded(v) => format!("{})", v.literal_text()),
                std::ops::Bound::Unbounded => "+inf)".to_owned(),
            };
            format!("{} in {lo}, {hi}", name(r.column))
        })
        .collect();
    for t in &scan.text {
        let op = if t.negated { "NOT LIKE" } else { "LIKE" };
        preds.push(format!("{} {op} '{}'", name(t.column), t.pattern_text));
    }
    format!(" pushdown={}", preds.join(" AND "))
}
