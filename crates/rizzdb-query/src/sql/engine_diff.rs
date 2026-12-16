//! The old-versus-new engine differential (feature `testing`): every `SELECT` this engine runs
//! through its SQL entry points is also bound once (`rizzdb_sql::bind`) and, when the new
//! engine (`rizzdb-exec`, ADR-0079) covers its shape, run there on the same snapshot with the
//! same parameter values. The two results must agree: the same columns and the same rows as a
//! multiset, or errors of the same kind. A difference panics, naming the statement.
//!
//!
//! A write (`INSERT`, `UPDATE`, `DELETE`) the new engine covers runs there first, inside a
//! savepoint that is then rolled back; the old engine then runs it for real. Their results (the
//! affected count or the `RETURNING` rows, or the error's kind) and the rows the new engine
//! wrote, read back by primary key after each run, must agree.
//!
//! `RIZZDB_ENGINE_DIFF=off` turns the differential off; `RIZZDB_ENGINE_DIFF=strict` also fails
//! a statement the new engine does not cover (the switch's gate).

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

use rizzdb_core::result::ResultSet;
use rizzdb_core::{Error, ResultBatch, Value};

use super::{SqlResult, Statement, StreamItem, pg_catalog};
use crate::reader::{Reader, ReaderCatalog};

/// Statements both engines ran and compared.
pub static COMPARED: AtomicU64 = AtomicU64::new(0);
/// `SELECT`s the new engine does not cover yet.
pub static UNCOVERED: AtomicU64 = AtomicU64::new(0);

/// Appends a byte per compared statement to `$RIZZDB_ENGINE_DIFF_TALLY/<pid>`, so a run of
/// many test processes can count them (`scripts/check-closeout.py` reports the sum).
fn tally() {
    static FILE: OnceLock<Option<std::sync::Mutex<std::fs::File>>> = OnceLock::new();
    let file = FILE.get_or_init(|| {
        let dir = std::env::var_os("RIZZDB_ENGINE_DIFF_TALLY")?;
        let path = std::path::Path::new(&dir).join(std::process::id().to_string());
        #[allow(clippy::disallowed_methods)] // a test report file, outside the engine's storage
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path);
        // lock: leaf (the tally file, held for one write)
        file.ok().map(std::sync::Mutex::new)
    });
    if let Some(f) = file {
        let mut f = f.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        // A count is a report, not a check: a failed write loses one.
        let _ = std::io::Write::write_all(&mut *f, b".");
    }
}

/// A result past this many value bytes is not compared, so an oracle that bounds a statement's
/// memory (the resource oracle) does not measure a second copy of a large result.
const MAX_COMPARED_BYTES: usize = 1 << 20;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Off,
    On,
    Strict,
}

fn mode() -> Mode {
    static MODE: OnceLock<Mode> = OnceLock::new();
    *MODE.get_or_init(|| match std::env::var("RIZZDB_ENGINE_DIFF").as_deref() {
        Ok("off") => Mode::Off,
        Ok("strict") => Mode::Strict,
        _ => Mode::On,
    })
}

/// Whether statements the new engine covers also run on it: engine-wide counters (the block
/// cache's) then count each such statement's reads twice.
#[must_use]
pub fn on() -> bool {
    mode() != Mode::Off
}

/// The new engine's run of a statement, to compare with the old engine's.
pub(super) struct Shadow {
    new: Result<ResultSet, Error>,
    /// A `LIMIT` or `OFFSET` over an order the statement leaves open: any rows of the right
    /// count are a correct answer.
    rows_open: bool,
}

/// Runs `stmt` with `params` through the new engine on `reader`; `None` when it is not a
/// `SELECT`, the differential is off, or the new engine does not cover the statement.
pub(super) fn shadow(reader: &impl Reader, stmt: &Statement, params: &[Value]) -> Option<Shadow> {
    if mode() == Mode::Off || !matches!(stmt, Statement::Select(_)) {
        return None;
    }
    let txn = reader.as_txn()?;
    let cat = pg_catalog::CatalogReader::new(reader);
    let parsed = rizzdb_sql::Parsed::from_ast(stmt.clone(), params.len());
    let hints = super::agreement::value_hints(params);
    let new = match rizzdb_sql::bind(&parsed, &ReaderCatalog(&cat), &hints) {
        Err(e) => Err(e),
        Ok(bound) => match rizzdb_exec::prepare(&bound) {
            Err(e) => Err(e),
            // The statement time differs between the two runs.
            Ok(Some(p)) if p.reads_clock() => {
                return uncovered(stmt);
            }
            Ok(Some(p)) => {
                let mut ctx = rizzdb_exec::ctx::QueryCtx::new(usize::MAX, 0)
                    .with_cancel_check(crate::budget::check_cancel);
                if p.calls_catalog() {
                    let snap = pg_catalog::CatalogFnSnapshot::of(reader);
                    ctx = ctx.with_catalog_funcs(super::catalog_funcs::snapshot_funcs(snap));
                }
                let storage = super::catalog_storage::CatalogStorage::new(reader, txn);
                // Its reads are not the measured statement's: they charge neither its memory
                // pool nor its profile and index counters (its cancellation still holds).
                let new = rizzdb_txn::ordered_entries_unrecorded(|| {
                    crate::budget::ExecCtx::unmetered().enter(|| {
                        rizzdb_core::profile::unrecorded(|| run_bounded(&p, params, &ctx, &storage))
                    })
                })?;
                return Some(Shadow {
                    new,
                    rows_open: p.limit_without_order(),
                });
            }
            Ok(None) => return uncovered(stmt),
        },
    };
    Some(Shadow {
        new,
        rows_open: false,
    })
}

/// Runs the write `stmt` through `old` on `txn`; when the differential is on and the new
/// engine covers it, first runs it through the new engine in a savepoint rolled back before
/// `old` runs, and panics unless the two agree.
pub(super) fn write(
    txn: &mut rizzdb_txn::Txn<'_>,
    stmt: &Statement,
    params: &[Value],
    old: impl FnOnce(&mut rizzdb_txn::Txn<'_>) -> Result<SqlResult, Error>,
) -> Result<SqlResult, Error> {
    let Some(p) = prepare_write(txn, stmt, params) else {
        return old(txn);
    };
    let (p, params) = match p {
        Ok(p) => p,
        Err(new) => {
            let res = old(txn);
            compare_write(stmt, res.as_ref(), Err(&new), None);
            return res;
        }
    };
    let params = &params[..];
    let table = p.table();
    let ctx = rizzdb_exec::ctx::QueryCtx::new(usize::MAX, 0)
        .with_cancel_check(crate::budget::check_cancel);
    let sp = txn.savepoint();
    let (new, keys, new_rows) = rizzdb_core::profile::unrecorded(|| {
        let res = p.execute_capturing(params, &ctx, txn);
        let keys = res.as_ref().ok().and_then(|r| r.written_keys.clone());
        let rows = keys.as_ref().and_then(|k| rows_at(txn, table, k));
        (res, keys, rows)
    });
    txn.rollback_to(sp);
    let res = old(txn);
    let old_rows = match (&res, &keys) {
        (Ok(_), Some(k)) => rizzdb_core::profile::unrecorded(|| rows_at(txn, table, k)),
        _ => None,
    };
    let rows = old_rows.zip(new_rows);
    compare_write(
        stmt,
        res.as_ref(),
        new.as_ref(),
        rows.as_ref().map(|(a, b)| (a, b)),
    );
    res
}

/// The new engine's plan of the write `stmt` and the parameters to run it with (its literals
/// after `params` when it runs as a shape shared with writes that differ only in them): `None`
/// when the differential is off or it is not a covered write; `Some(Err)` when binding fails.
fn prepare_write(
    txn: &rizzdb_txn::Txn<'_>,
    stmt: &Statement,
    params: &[Value],
) -> Option<Result<super::write_template::Shaped, Error>> {
    if mode() == Mode::Off
        || !matches!(
            stmt,
            Statement::Delete { .. } | Statement::Update { .. } | Statement::Insert { .. }
        )
    {
        return None;
    }
    if let Some(version) = rizzdb_exec::storage::Storage::plan_catalog_version(txn)
        && let Some(shaped) = super::write_template::plan(
            txn,
            stmt,
            params,
            version,
            |v| super::agreement::value_hints(std::slice::from_ref(v))[0],
            |p| !write_uncovered(p),
        )
    {
        return Some(Ok(shaped));
    }
    let cat = pg_catalog::CatalogReader::new(txn);
    let parsed = rizzdb_sql::Parsed::from_ast(stmt.clone(), params.len());
    let hints = super::agreement::value_hints(params);
    let bound = match rizzdb_sql::bind(&parsed, &ReaderCatalog(&cat), &hints) {
        Ok(b) => b,
        Err(e) => return Some(Err(e)),
    };
    match rizzdb_exec::prepare_write(bound, txn) {
        Err(e) => Some(Err(e)),
        Ok(Some(p)) if write_uncovered(&p) => uncovered(stmt).and(None),
        Ok(Some(p)) => Some(Ok((std::sync::Arc::new(p), params.to_vec()))),
        Ok(None) => uncovered(stmt).and(None),
    }
}

/// Whether the differential leaves the planned write `p` out: a write reads the transaction
/// alone (no catalog views or catalog functions), and the statement time differs between runs.
fn write_uncovered(p: &rizzdb_exec::PreparedWrite) -> bool {
    p.reads_clock() || p.calls_catalog() || p.tables().any(pg_catalog::CatalogView::is_view)
}

/// The rows of `table` with the primary keys `keys`, as debug strings (`None` for an absent
/// key).
fn rows_at(
    txn: &rizzdb_txn::Txn<'_>,
    table: rizzdb_core::TableId,
    keys: &[Vec<Value>],
) -> Option<Vec<String>> {
    keys.iter()
        .map(|k| {
            let row = txn.get_by_pk(table, k).ok()?;
            Some(format!("{:?}", row.map(|(_, r)| r.values().to_vec())))
        })
        .collect()
}

/// Panics unless the old engine's write result `old` agrees with the new engine's `new`, and
/// the rows the new engine wrote, read back after each run (`rows`: old, new), agree.
fn compare_write(
    stmt: &Statement,
    old: Result<&SqlResult, &Error>,
    new: Result<&rizzdb_exec::WriteResult, &Error>,
    rows: Option<(&Vec<String>, &Vec<String>)>,
) {
    let refused = |e: &Error| {
        matches!(
            e,
            Error::MemoryBudgetExceeded { .. } | Error::QueryCancelled { .. }
        )
    };
    if old.is_err_and(refused) || new.is_err_and(refused) {
        return;
    }
    let difference = match (old, new) {
        (Ok(SqlResult::Affected(a)), Ok(b)) if b.returning.is_none() => {
            (*a != b.affected).then(|| format!("old affected {a}, new affected {}", b.affected))
        }
        (Ok(SqlResult::Query(a)), Ok(b)) => match &b.returning {
            Some(_) if approx_bytes(a.batches()) > MAX_COMPARED_BYTES => None,
            Some(r) => compare_results(a, r),
            None => Some("old returned rows, new did not".into()),
        },
        (Ok(a), Ok(b)) => Some(format!("old {a:?}, new {b:?}")),
        (Err(a), Err(b)) if std::mem::discriminant(a) == std::mem::discriminant(b) => None,
        (Err(a), Err(b)) => Some(format!("old error {a}, new error {b}")),
        (Ok(a), Err(b)) => Some(format!("old {a:?}, new failed: {b}")),
        (Err(a), Ok(b)) => Some(format!("old failed ({a}), new {b:?}")),
    }
    .or_else(|| {
        let (a, b) = rows?;
        (a != b).then(|| {
            format!("the rows the new engine wrote differ after the write: old {a:?}, new {b:?}")
        })
    });
    COMPARED.fetch_add(1, Ordering::Relaxed);
    tally();
    if let Some(d) = difference {
        panic!("old-versus-new engine: {d}\nstatement: {stmt:?}");
    }
}

/// The new engine's result of `p`, or `None` once it passes [`MAX_COMPARED_BYTES`] (not
/// compared, so not computed further).
fn run_bounded(
    p: &rizzdb_exec::Prepared,
    params: &[Value],
    ctx: &rizzdb_exec::ctx::QueryCtx,
    storage: &dyn rizzdb_exec::storage::Storage,
) -> Option<Result<ResultSet, Error>> {
    let params = match p.bind_params(params) {
        Ok(v) => v,
        Err(e) => return Some(Err(e)),
    };
    let out = match p.execute(&params, ctx, storage) {
        Ok(out) => out,
        Err(e) => return Some(Err(e)),
    };
    let mut batches = Vec::new();
    let mut bytes = 0;
    for b in out {
        match b {
            Ok(b) => {
                bytes += approx_bytes(std::slice::from_ref(&b));
                if bytes > MAX_COMPARED_BYTES {
                    return None;
                }
                batches.push(b);
            }
            Err(e) => return Some(Err(e)),
        }
    }
    Some(Ok(ResultSet::new(p.columns().to_vec(), batches)))
}

fn uncovered(stmt: &Statement) -> Option<Shadow> {
    UNCOVERED.fetch_add(1, Ordering::Relaxed);
    if mode() == Mode::Strict {
        panic!("old-versus-new engine: the new engine does not cover\n{stmt:?}");
    }
    None
}

impl Shadow {
    /// Panics unless the old engine's `old` agrees with the new engine's result.
    pub(super) fn compare(
        &self,
        stmt: &Statement,
        sql: Option<&str>,
        old: Result<&ResultSet, &Error>,
    ) {
        if let Ok(rs) = old
            && approx_bytes(rs.batches()) > MAX_COMPARED_BYTES
        {
            return;
        }
        // How much memory a statement may use is the resource oracle's question, not this one.
        let refused = |e: &Error| {
            matches!(
                e,
                Error::MemoryBudgetExceeded { .. } | Error::QueryCancelled { .. }
            )
        };
        // A prepared statement whose result shape changed under it fails before it runs; the
        // shadow binds afresh, so there is nothing to compare.
        let reshaped = |e: &Error| matches!(e, Error::Unsupported { message } if message.contains("must not change result type"));
        if old.is_err_and(|e| refused(e) || reshaped(e)) || self.new.as_ref().is_err_and(refused) {
            return;
        }
        let difference = match (old, &self.new) {
            (Ok(a), Ok(b)) if self.rows_open => {
                (a.columns() != b.columns() || a.row_count() != b.row_count()).then(|| {
                    format!(
                        "old {} rows of {:?}, new {} rows of {:?}",
                        a.row_count(),
                        a.columns(),
                        b.row_count(),
                        b.columns()
                    )
                })
            }
            (Ok(a), Ok(b)) => compare_results(a, b),
            (Err(a), Err(b)) if std::mem::discriminant(a) == std::mem::discriminant(b) => None,
            (Err(a), Err(b)) => Some(format!("old error {a}, new error {b}")),
            (Ok(a), Err(b)) => Some(format!(
                "old returned {} rows, new failed: {b}",
                a.row_count()
            )),
            (Err(a), Ok(b)) => Some(format!(
                "old failed ({a}), new returned {} rows",
                b.row_count()
            )),
        };
        COMPARED.fetch_add(1, Ordering::Relaxed);
        tally();
        if let Some(d) = difference {
            match sql {
                Some(sql) => panic!("old-versus-new engine: {d}\nSQL: {sql}"),
                None => panic!("old-versus-new engine: {d}\nstatement: {stmt:?}"),
            }
        }
    }
}

/// The difference between two results: columns, then rows as multisets.
fn compare_results(old: &ResultSet, new: &ResultSet) -> Option<String> {
    if old.columns() != new.columns() {
        return Some(format!(
            "columns differ: old {:?}, new {:?}",
            old.columns(),
            new.columns()
        ));
    }
    let (mut a, mut b) = (keyed(old), keyed(new));
    a.sort();
    b.sort();
    if a == b {
        return None;
    }
    let only_old: Vec<&String> = a.iter().filter(|r| !b.contains(r)).take(3).collect();
    let only_new: Vec<&String> = b.iter().filter(|r| !a.contains(r)).take(3).collect();
    Some(format!(
        "rows differ: old {} rows, new {}; only in old {only_old:?}, only in new {only_new:?}",
        a.len(),
        b.len()
    ))
}

/// Each row as a comparable key (its values' debug form, so values of different variants differ).
fn keyed(rs: &ResultSet) -> Vec<String> {
    rs.rows().map(|r| format!("{:?}", r.to_vec())).collect()
}

fn approx_bytes(batches: &[ResultBatch]) -> usize {
    batches
        .iter()
        .flat_map(|b| b.rows())
        .map(|r| {
            r.to_vec()
                .iter()
                .map(|v| match v {
                    Value::Text(s) => s.len() + 16,
                    Value::Bytes(b) => b.len() + 16,
                    _ => 16,
                })
                .sum::<usize>()
        })
        .sum()
}

/// Collects a streamed result for [`Shadow::compare`], up to [`MAX_COMPARED_BYTES`].
pub(super) struct Collector {
    columns: Vec<(String, rizzdb_core::DataType)>,
    batches: Vec<ResultBatch>,
    bytes: usize,
}

impl Collector {
    pub(super) fn new() -> Self {
        Self {
            columns: Vec::new(),
            batches: Vec::new(),
            bytes: 0,
        }
    }

    pub(super) fn item(&mut self, item: &StreamItem<'_>) {
        match item {
            StreamItem::Columns(cols) => self.columns = cols.to_vec(),
            StreamItem::Batch(b) if self.bytes <= MAX_COMPARED_BYTES => {
                self.bytes += approx_bytes(std::slice::from_ref(b));
                self.batches.push(b.clone());
            }
            StreamItem::Batch(_) => {}
        }
    }

    /// The collected result, or `None` past the byte cap.
    pub(super) fn finish(self) -> Option<ResultSet> {
        (self.bytes <= MAX_COMPARED_BYTES).then(|| ResultSet::new(self.columns, self.batches))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rizzdb_core::DataType;
    use rizzdb_txn::{Engine, EngineConfig};

    fn rs(dt: DataType, rows: Vec<Value>) -> ResultSet {
        ResultSet::from_rows(
            vec![("a".to_owned(), dt)],
            rows.into_iter().map(|v| vec![v]).collect(),
        )
    }

    fn select() -> Statement {
        super::super::parse_sql("SELECT 1").unwrap()
    }

    #[test]
    fn statements_run_through_both_engines() {
        let vfs = std::sync::Arc::new(rizzdb_log::SimVfs::new(1));
        let engine = Engine::create(vfs, EngineConfig::default()).unwrap();
        let before = COMPARED.load(Ordering::Relaxed);
        let rs = super::super::execute_sql_query(&engine.begin_read_only(), "SELECT 1, 'a', NULL")
            .unwrap();
        assert_eq!(rs.row_count(), 1);
        let p = super::super::prepare_sql("SELECT $1, $2").unwrap();
        p.query(
            &engine.begin_read_only(),
            &[Value::Int64(3), Value::Text("t".into())],
        )
        .unwrap();
        // Counted by every test of this binary at once, so only a lower bound holds.
        assert!(COMPARED.load(Ordering::Relaxed) >= before + 2);
    }

    #[test]
    fn equal_results_agree_in_any_row_order() {
        let a = rs(DataType::Int64, vec![Value::Int64(1), Value::Int64(2)]);
        let b = rs(DataType::Int64, vec![Value::Int64(2), Value::Int64(1)]);
        Shadow {
            new: Ok(b),
            rows_open: false,
        }
        .compare(&select(), None, Ok(&a));
        let e = Error::InvalidQuery {
            message: "x".into(),
        };
        let e2 = Error::InvalidQuery {
            message: "y".into(),
        };
        Shadow {
            new: Err(e2),
            rows_open: false,
        }
        .compare(&select(), None, Err(&e));
    }

    #[test]
    #[should_panic(expected = "rows differ")]
    fn a_wrong_row_is_a_difference() {
        let a = rs(DataType::Int64, vec![Value::Int64(1)]);
        let b = rs(DataType::Int64, vec![Value::Int64(2)]);
        Shadow {
            new: Ok(b),
            rows_open: false,
        }
        .compare(&select(), Some("SELECT 1"), Ok(&a));
    }

    #[test]
    #[should_panic(expected = "columns differ")]
    fn a_wrong_type_is_a_difference() {
        let a = rs(DataType::Int64, vec![Value::Int64(1)]);
        let b = rs(DataType::Float64, vec![Value::float(1.0)]);
        Shadow {
            new: Ok(b),
            rows_open: false,
        }
        .compare(&select(), Some("SELECT 1"), Ok(&a));
    }

    #[test]
    #[should_panic(expected = "old error")]
    fn a_wrong_error_kind_is_a_difference() {
        let e = Error::InvalidQuery {
            message: "x".into(),
        };
        let new = Error::NumericOverflow;
        Shadow {
            new: Err(new),
            rows_open: false,
        }
        .compare(&select(), Some("SELECT 1"), Err(&e));
    }

    #[test]
    #[should_panic(expected = "new failed")]
    fn one_engine_failing_is_a_difference() {
        let a = rs(DataType::Int64, vec![Value::Int64(1)]);
        let e = Error::InvalidQuery {
            message: "x".into(),
        };
        Shadow {
            new: Err(e),
            rows_open: false,
        }
        .compare(&select(), Some("SELECT 1"), Ok(&a));
    }
}
