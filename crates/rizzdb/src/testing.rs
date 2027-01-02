//! Structure-aware SQL fuzzing harness using [`arbitrary`] (`ADR-0011`, `ADR-0080`).
//!
//! Generates syntactically valid multi-statement SQL workloads (DDL, DML, savepoints/transactions,
//! joins, aggregates, `DISTINCT`, `ORDER BY`/`LIMIT`, CTEs, JSON paths, and full-text predicates)
//! from arbitrary bytes and executes them differentially against row-primary and column-primary
//! in-memory [`Database`] instances, asserting zero panics, zero leaked query-memory reservations,
//! and exact result equivalence.

use std::fmt::Write as _;

use arbitrary::{Arbitrary, Unstructured};

use crate::{Database, DatabaseConfig, Error, QueryRows, StorageKind, Value};

const MAX_FUZZ_BYTES: usize = 16 * 1024;
const MAX_DML_OPS: usize = 24;
const MAX_QUERIES: usize = 14;

/// Small domain of SQL string tags so joins, predicates, and `GROUP BY` frequently hit matches.
const TAGS: [&str; 6] = ["alpha", "beta", "gamma", "delta", "quantum", "ledger"];
const TIERS: [&str; 3] = ["gold", "silver", "bronze"];
const TIMES: [&str; 4] = ["00:00:00", "08:15:30.25", "12:00:00", "23:59:59"];
const INTERVALS: [&str; 4] = ["1 mon", "30 days", "720:00:00", "1 day 02:30:00"];
const TSTZ_LITS: [&str; 4] = [
    "2026-03-08 07:30:00+00",
    "2026-06-15 18:45:00+00",
    "2026-11-01 05:30:00+00",
    "2026-12-31 23:30:00+00",
];
const TIMEZONES: [&str; 4] = ["UTC", "America/New_York", "Asia/Kolkata", "Pacific/Chatham"];

/// Compile-time exhaustive per-[`rizzdb_core::DataType`] SQL fixture (`(ddl_type, lit_a, lit_b)`)
/// used to build and query the `t_all_types` differential witness table.
///
/// Adding a new `DataType` variant fails compilation and `cargo xtask health --check` until
/// covered here with zero wildcard (`_`) or empty arms.
fn sql_structured_type_fixture(
    dt: rizzdb_core::DataType,
) -> (&'static str, &'static str, &'static str) {
    use rizzdb_core::DataType;
    match dt {
        DataType::Int16 => ("SMALLINT", "-7", "12"),
        DataType::Int32 => ("INTEGER", "-100", "42"),
        DataType::Int64 => ("BIGINT", "-10000", "9001"),
        DataType::Float32 => ("REAL", "1.5::real", "2.25::real"),
        DataType::Float64 => ("DOUBLE PRECISION", "3.5", "-0.25"),
        DataType::Bool => ("BOOLEAN", "TRUE", "FALSE"),
        DataType::Text => ("TEXT", "'alpha'", "'beta'"),
        DataType::Json => ("JSONB", "'{\"k\":1}'::jsonb", "'{\"k\":2}'::jsonb"),
        DataType::Decimal { .. } => ("NUMERIC(12, 2)", "12.34", "-5.50"),
        DataType::Date => ("DATE", "DATE '2026-03-08'", "DATE '2026-11-01'"),
        DataType::Timestamp => (
            "TIMESTAMP",
            "TIMESTAMP '2026-03-08 02:30:00'",
            "TIMESTAMP '2026-11-01 01:30:00'",
        ),
        DataType::Bytes => ("BYTEA", "'\\xdeadbeef'::bytea", "'\\x00ff'::bytea"),
        DataType::Uuid => (
            "UUID",
            "'550e8400-e29b-41d4-a716-446655440000'::uuid",
            "'6ba7b810-9dad-11d1-80b4-00c04fd430c8'::uuid",
        ),
        DataType::Timestamptz => (
            "TIMESTAMPTZ",
            "TIMESTAMPTZ '2026-03-08 07:30:00+00'",
            "TIMESTAMPTZ '2026-11-01 05:30:00+00'",
        ),
        DataType::Interval => ("INTERVAL", "INTERVAL '1 mon'", "INTERVAL '30 days'"),
        DataType::Time => ("TIME", "TIME '08:15:30.125'", "TIME '23:59:59'"),
        DataType::Enum(_) => ("fuzz_tier", "'bronze'::fuzz_tier", "'gold'::fuzz_tier"),
        DataType::Array(_) => ("INTEGER[]", "ARRAY[1, 2]", "ARRAY[2, 3]"),
    }
}

/// Optional index configuration enabled on the fuzz schema before running DML/queries.
#[derive(Clone, Copy, Debug, Arbitrary)]
struct IndexSetup {
    ordered_t1_grp_val: bool,
    bitmap_t1_tag: bool,
    fts_t1_tag: bool,
    ordered_t2_t1id: bool,
    partial_t1_active: bool,
    expr_t1_lower_tag: bool,
}

/// Binary comparison operator used in generated SQL predicates.
#[derive(Clone, Copy, Debug, Arbitrary)]
enum CmpOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

impl CmpOp {
    const fn as_sql(self) -> &'static str {
        match self {
            Self::Eq => "=",
            Self::Ne => "<>",
            Self::Lt => "<",
            Self::Le => "<=",
            Self::Gt => ">",
            Self::Ge => ">=",
        }
    }
}

/// Atomic SQL predicate over `t1` columns.
#[derive(Clone, Debug, Arbitrary)]
enum AtomPred {
    GrpCmp { op: CmpOp, rhs: u8 },
    ValCmp { op: CmpOp, rhs: i8 },
    ValNull { is_null: bool },
    TagEq { tag_idx: u8, negated: bool },
    FlagEq { val: bool },
    GrpIn { a: u8, b: u8, c: u8 },
    ValBetween { lo: i8, hi: i8 },
    JsonTierEq { tier_idx: u8 },
    MoodCmp { op: CmpOp, tier_idx: u8 },
}

impl AtomPred {
    fn render(&self, alias: &str, out: &mut String) {
        let p = if alias.is_empty() {
            String::new()
        } else {
            format!("{alias}.")
        };
        match *self {
            Self::GrpCmp { op, rhs } => {
                let _ = write!(out, "{p}grp {} {}", op.as_sql(), i64::from(rhs % 8));
            }
            Self::ValCmp { op, rhs } => {
                let _ = write!(out, "{p}val {} {}", op.as_sql(), i64::from(rhs) % 40);
            }
            Self::ValNull { is_null } => {
                if is_null {
                    let _ = write!(out, "{p}val IS NULL");
                } else {
                    let _ = write!(out, "{p}val IS NOT NULL");
                }
            }
            Self::TagEq { tag_idx, negated } => {
                let tag = TAGS[usize::from(tag_idx) % TAGS.len()];
                let op = if negated { "<>" } else { "=" };
                let _ = write!(out, "{p}tag {op} '{tag}'");
            }
            Self::FlagEq { val } => {
                let lit = if val { "TRUE" } else { "FALSE" };
                let _ = write!(out, "{p}flag = {lit}");
            }
            Self::GrpIn { a, b, c } => {
                let _ = write!(out, "{p}grp IN ({}, {}, {})", a % 8, b % 8, c % 8);
            }
            Self::ValBetween { lo, hi } => {
                let a = i64::from(lo) % 40;
                let b = i64::from(hi) % 40;
                let (min_v, max_v) = if a <= b { (a, b) } else { (b, a) };
                let _ = write!(out, "{p}val BETWEEN {min_v} AND {max_v}");
            }
            Self::JsonTierEq { tier_idx } => {
                let tier = TIERS[usize::from(tier_idx) % TIERS.len()];
                let _ = write!(out, "{p}meta.tier = '{tier}'");
            }
            Self::MoodCmp { op, tier_idx } => {
                let tier = TIERS[usize::from(tier_idx) % TIERS.len()];
                let _ = write!(out, "{p}mood {} '{tier}'::fuzz_tier", op.as_sql());
            }
        }
    }
}

/// Compound boolean predicate combining up to two atomic predicates.
#[derive(Clone, Debug, Arbitrary)]
enum PredExpr {
    Single(AtomPred),
    And(AtomPred, AtomPred),
    Or(AtomPred, AtomPred),
    Not(AtomPred),
}

impl PredExpr {
    fn render(&self, alias: &str) -> String {
        let mut s = String::new();
        match self {
            Self::Single(a) => a.render(alias, &mut s),
            Self::And(a, b) => {
                s.push('(');
                a.render(alias, &mut s);
                s.push_str(" AND ");
                b.render(alias, &mut s);
                s.push(')');
            }
            Self::Or(a, b) => {
                s.push('(');
                a.render(alias, &mut s);
                s.push_str(" OR ");
                b.render(alias, &mut s);
                s.push(')');
            }
            Self::Not(a) => {
                s.push_str("NOT (");
                a.render(alias, &mut s);
                s.push(')');
            }
        }
        s
    }
}

/// One DML or transaction-control operation over `t1` / `t2`.
#[derive(Clone, Debug, Arbitrary)]
enum DmlOp {
    InsertT1 {
        id: u8,
        grp: u8,
        val: Option<i8>,
        tag_idx: u8,
        flag: bool,
        tier_idx: u8,
        on_conflict_update: bool,
    },
    InsertT2 {
        id: u8,
        t1_id: u8,
        score: Option<i8>,
        note_idx: u8,
        on_conflict_nothing: bool,
    },
    UpdateT1 {
        pred: AtomPred,
        new_val: Option<i8>,
        new_tag_idx: u8,
    },
    DeleteT1 {
        pred: AtomPred,
    },
    DeleteT2 {
        id_mod: u8,
    },
    UpdateT1FromT2 {
        grp_mod: u8,
    },
    DeleteT2UsingT1 {
        grp_mod: u8,
    },
    SavepointBlock {
        id: u8,
        grp: u8,
        val: i8,
        rollback_savepoint: bool,
        commit_outer: bool,
    },
}

/// One structured analytical or OLTP `SELECT` query.
#[derive(Clone, Debug, Arbitrary)]
enum QueryOp {
    FilterScan {
        pred: Option<PredExpr>,
        distinct: bool,
        order_desc: bool,
        limit: Option<u8>,
        offset: Option<u8>,
    },
    GroupAgg {
        pred: Option<PredExpr>,
        having_min_cnt: Option<u8>,
        order_desc: bool,
    },
    JoinT1T2 {
        left_join: bool,
        pred: Option<PredExpr>,
        group_by_tag: bool,
        limit: Option<u8>,
    },
    CteFilter {
        pred: PredExpr,
        min_val: i8,
    },
    ScalarFuncs {
        pred: Option<AtomPred>,
    },
    FtsSearch {
        term_idx: u8,
        limit: u8,
    },
    CteDag {
        pred: PredExpr,
        materialized: bool,
        reuse: bool,
    },
    WithRecursive {
        depth: u8,
        union_all: bool,
    },
    Window {
        pred: Option<PredExpr>,
        sliding: bool,
        single_partition: bool,
    },
    SetOp {
        kind: u8,
    },
    LateralJoin {
        pred: Option<AtomPred>,
    },
    DistinctOn {
        desc: bool,
    },
    RowConstructor {
        grp_rhs: u8,
        val_rhs: i8,
    },
    FetchWithTies {
        lim: u8,
    },
    AllTypesAndTz {
        tz_idx: u8,
    },
    PrepareExecute {
        min_grp: u8,
    },
}

/// Complete structure-aware SQL program derived via [`arbitrary::Arbitrary`].
#[derive(Clone, Debug, Arbitrary)]
pub struct StructuredSqlProgram {
    indexes: IndexSetup,
    dml: Vec<DmlOp>,
    queries: Vec<QueryOp>,
}

impl StructuredSqlProgram {
    fn render_setup(&self) -> Vec<String> {
        let mut all_types: Vec<rizzdb_core::DataType> =
            rizzdb_core::DataType::SCALAR_SAMPLE_TYPES.to_vec();
        all_types.push(rizzdb_core::DataType::Array(
            rizzdb_core::ArrayElemType::Int32,
        ));
        let mut col_defs = vec!["id INT PRIMARY KEY".to_owned()];
        let mut row1_vals = vec!["1".to_owned()];
        let mut row2_vals = vec!["2".to_owned()];
        let mut row3_vals = vec!["3".to_owned()];
        for (idx, dt) in all_types.into_iter().enumerate() {
            let (ddl_ty, lit_a, lit_b) = sql_structured_type_fixture(dt);
            col_defs.push(format!("c{idx} {ddl_ty}"));
            row1_vals.push(lit_a.to_owned());
            row2_vals.push(lit_b.to_owned());
            row3_vals.push("NULL".to_owned());
        }
        let mut stmts = vec![
            "CREATE TYPE fuzz_tier AS ENUM ('bronze', 'silver', 'gold')".to_owned(),
            format!("CREATE TABLE t_all_types ({})", col_defs.join(", ")),
            format!(
                "INSERT INTO t_all_types VALUES ({}), ({}), ({})",
                row1_vals.join(", "),
                row2_vals.join(", "),
                row3_vals.join(", ")
            ),
            "CREATE TABLE t1 (id INT PRIMARY KEY, grp INT NOT NULL, val INT, tag TEXT NOT NULL, flag BOOL NOT NULL, meta JSON NOT NULL, mood fuzz_tier NOT NULL DEFAULT 'bronze', tod TIME, dur INTERVAL, ts_tz TIMESTAMPTZ)".to_owned(),
            "CREATE TABLE t2 (id INT PRIMARY KEY, t1_id INT NOT NULL, score INT, note TEXT NOT NULL)".to_owned(),
        ];
        if self.indexes.ordered_t1_grp_val {
            stmts.push(
                "CREATE INDEX idx_t1_grp_val ON t1 USING ORDERED (grp ASC, val DESC, id ASC)"
                    .to_owned(),
            );
        }
        if self.indexes.bitmap_t1_tag {
            stmts.push("CREATE INDEX idx_t1_tag_bmp ON t1 USING BITMAP (tag, grp)".to_owned());
        }
        if self.indexes.fts_t1_tag {
            stmts.push("CREATE INDEX idx_t1_tag_fts ON t1 USING FULLTEXT (tag)".to_owned());
        }
        if self.indexes.ordered_t2_t1id {
            stmts.push(
                "CREATE INDEX idx_t2_t1id ON t2 USING ORDERED (t1_id ASC, id ASC)".to_owned(),
            );
        }
        if self.indexes.partial_t1_active {
            stmts.push(
                "CREATE INDEX idx_t1_partial_flag ON t1 USING ORDERED (grp ASC, id ASC) WHERE flag = TRUE"
                    .to_owned(),
            );
        }
        if self.indexes.expr_t1_lower_tag {
            stmts.push(
                "CREATE INDEX idx_t1_expr_lower_tag ON t1 USING ORDERED (LOWER(tag))".to_owned(),
            );
        }
        stmts
    }
}

fn render_opt_i64(v: Option<i8>) -> String {
    match v {
        Some(n) => (i64::from(n) % 40).to_string(),
        None => "NULL".to_owned(),
    }
}

fn render_dml(op: &DmlOp) -> Vec<String> {
    match op {
        DmlOp::InsertT1 {
            id,
            grp,
            val,
            tag_idx,
            flag,
            tier_idx,
            on_conflict_update,
        } => {
            let id_v = i64::from(id % 32);
            let grp_v = i64::from(grp % 8);
            let val_s = render_opt_i64(*val);
            let tag = TAGS[usize::from(*tag_idx) % TAGS.len()];
            let flag_s = if *flag { "TRUE" } else { "FALSE" };
            let tier = TIERS[usize::from(*tier_idx) % TIERS.len()];
            let meta = format!(r#"{{"tier":"{tier}","rank":{}}}"#, grp_v);
            let tod = TIMES[usize::from(*id) % TIMES.len()];
            let dur = INTERVALS[usize::from(*grp) % INTERVALS.len()];
            let tstz = TSTZ_LITS[usize::from(*tag_idx) % TSTZ_LITS.len()];
            let suffix = if *on_conflict_update {
                format!(
                    " ON CONFLICT (id) DO UPDATE SET grp = {grp_v}, val = {val_s}, tag = '{tag}', mood = '{tier}'::fuzz_tier"
                )
            } else {
                " ON CONFLICT DO NOTHING".to_owned()
            };
            vec![format!(
                "INSERT INTO t1 (id, grp, val, tag, flag, meta, mood, tod, dur, ts_tz) \
                 VALUES ({id_v}, {grp_v}, {val_s}, '{tag}', {flag_s}, '{meta}', '{tier}'::fuzz_tier, TIME '{tod}', INTERVAL '{dur}', TIMESTAMPTZ '{tstz}'){suffix}"
            )]
        }
        DmlOp::InsertT2 {
            id,
            t1_id,
            score,
            note_idx,
            on_conflict_nothing,
        } => {
            let id_v = i64::from(id % 32);
            let fk_v = i64::from(t1_id % 32);
            let score_s = render_opt_i64(*score);
            let note = TAGS[usize::from(*note_idx) % TAGS.len()];
            let suffix = if *on_conflict_nothing {
                " ON CONFLICT DO NOTHING"
            } else {
                ""
            };
            vec![format!(
                "INSERT INTO t2 (id, t1_id, score, note) VALUES ({id_v}, {fk_v}, {score_s}, '{note}'){suffix}"
            )]
        }
        DmlOp::UpdateT1 {
            pred,
            new_val,
            new_tag_idx,
        } => {
            let mut cond = String::new();
            pred.render("", &mut cond);
            let val_s = render_opt_i64(*new_val);
            let tag = TAGS[usize::from(*new_tag_idx) % TAGS.len()];
            vec![format!(
                "UPDATE t1 SET val = {val_s}, tag = '{tag}' WHERE {cond}"
            )]
        }
        DmlOp::DeleteT1 { pred } => {
            let mut cond = String::new();
            pred.render("", &mut cond);
            vec![format!("DELETE FROM t1 WHERE {cond}")]
        }
        DmlOp::DeleteT2 { id_mod } => {
            vec![format!("DELETE FROM t2 WHERE id = {}", id_mod % 32)]
        }
        DmlOp::UpdateT1FromT2 { grp_mod } => {
            let g = i64::from(*grp_mod % 8);
            vec![format!(
                "UPDATE t1 SET val = COALESCE(t1.val, 0) + COALESCE(t2.score, 1) \
                 FROM t2 WHERE t1.id = t2.t1_id AND t1.grp <= {g}"
            )]
        }
        DmlOp::DeleteT2UsingT1 { grp_mod } => {
            let g = i64::from(*grp_mod % 8);
            vec![format!(
                "DELETE FROM t2 USING t1 WHERE t2.t1_id = t1.id AND t1.grp = {g}"
            )]
        }
        DmlOp::SavepointBlock {
            id,
            grp,
            val,
            rollback_savepoint,
            commit_outer,
        } => {
            let id_v = i64::from(id % 32);
            let grp_v = i64::from(grp % 8);
            let val_v = i64::from(*val) % 40;
            let mut seq = vec![
                "BEGIN".to_owned(),
                format!(
                    "INSERT INTO t1 (id, grp, val, tag, flag, meta) VALUES ({id_v}, {grp_v}, {val_v}, 'alpha', TRUE, '{{\"tier\":\"gold\"}}') ON CONFLICT (id) DO UPDATE SET val = {val_v}"
                ),
                "SAVEPOINT sp1".to_owned(),
                format!("DELETE FROM t1 WHERE id = {}", (id_v + 1) % 32),
            ];
            if *rollback_savepoint {
                seq.push("ROLLBACK TO SAVEPOINT sp1".to_owned());
            } else {
                seq.push("RELEASE SAVEPOINT sp1".to_owned());
            }
            if *commit_outer {
                seq.push("COMMIT".to_owned());
            } else {
                seq.push("ROLLBACK".to_owned());
            }
            seq
        }
    }
}

/// Returns `(sql, deterministic_order)`.
fn render_query(op: &QueryOp, has_fts: bool) -> Option<(String, bool)> {
    match op {
        QueryOp::FilterScan {
            pred,
            distinct,
            order_desc,
            limit,
            offset,
        } => {
            let dist = if *distinct { "DISTINCT " } else { "" };
            let where_clause = pred
                .as_ref()
                .map_or(String::new(), |p| format!(" WHERE {}", p.render("")));
            let dir = if *order_desc { "DESC" } else { "ASC" };
            let mut sql = if *distinct {
                format!(
                    "SELECT {dist}grp, tag, flag FROM t1{where_clause} ORDER BY grp {dir}, tag ASC, flag ASC"
                )
            } else {
                format!(
                    "SELECT id, grp, val, tag, flag FROM t1{where_clause} ORDER BY val {dir} NULLS LAST, id ASC"
                )
            };
            if let Some(lim) = limit {
                let _ = write!(sql, " LIMIT {}", (*lim % 16) + 1);
            }
            if let Some(off) = offset {
                let _ = write!(sql, " OFFSET {}", *off % 5);
            }
            Some((sql, true))
        }
        QueryOp::GroupAgg {
            pred,
            having_min_cnt,
            order_desc,
        } => {
            let where_clause = pred
                .as_ref()
                .map_or(String::new(), |p| format!(" WHERE {}", p.render("")));
            let having =
                having_min_cnt.map_or(String::new(), |c| format!(" HAVING COUNT(*) >= {}", c % 4));
            let dir = if *order_desc { "DESC" } else { "ASC" };
            let sql = format!(
                "SELECT grp, COUNT(*) AS cnt, SUM(val) AS sum_v, MIN(val) AS min_v, MAX(val) AS max_v FROM t1{where_clause} GROUP BY grp{having} ORDER BY grp {dir}"
            );
            Some((sql, true))
        }
        QueryOp::JoinT1T2 {
            left_join,
            pred,
            group_by_tag,
            limit,
        } => {
            let kind = if *left_join {
                "LEFT JOIN"
            } else {
                "INNER JOIN"
            };
            let where_clause = pred
                .as_ref()
                .map_or(String::new(), |p| format!(" WHERE {}", p.render("a")));
            let mut sql = if *group_by_tag {
                format!(
                    "SELECT a.tag, COUNT(*) AS cnt, SUM(b.score) AS total_score FROM t1 a {kind} t2 b ON a.id = b.t1_id{where_clause} GROUP BY a.tag ORDER BY a.tag ASC"
                )
            } else {
                format!(
                    "SELECT a.id, a.tag, b.id AS b_id, b.score FROM t1 a {kind} t2 b ON a.id = b.t1_id{where_clause} ORDER BY a.id ASC, b.id ASC NULLS LAST"
                )
            };
            if let Some(lim) = limit {
                let _ = write!(sql, " LIMIT {}", (*lim % 20) + 1);
            }
            Some((sql, true))
        }
        QueryOp::CteFilter { pred, min_val } => {
            let cond = pred.render("");
            let thresh = i64::from(*min_val) % 40;
            let sql = format!(
                "WITH base AS (SELECT id, grp, COALESCE(val, 0) AS v, tag FROM t1 WHERE {cond}) \
                 SELECT id, grp, v, tag FROM base WHERE v >= {thresh} ORDER BY id ASC"
            );
            Some((sql, true))
        }
        QueryOp::ScalarFuncs { pred } => {
            let where_clause = pred.as_ref().map_or(String::new(), |p| {
                let mut s = String::from(" WHERE ");
                p.render("", &mut s);
                s
            });
            let sql = format!(
                "SELECT id, ABS(COALESCE(val, -1)) AS abs_v, LOWER(tag) AS ltag, LENGTH(tag) AS tlen \
                 FROM t1{where_clause} ORDER BY id ASC"
            );
            Some((sql, true))
        }
        QueryOp::FtsSearch { term_idx, limit } => {
            if !has_fts {
                return None;
            }
            let term = TAGS[usize::from(*term_idx) % TAGS.len()];
            let lim = (*limit % 12) + 1;
            let sql = format!(
                "SELECT id, tag FROM t1 WHERE fts_match('{term}') ORDER BY id ASC LIMIT {lim}"
            );
            Some((sql, true))
        }
        QueryOp::CteDag {
            pred,
            materialized,
            reuse,
        } => {
            let cond = pred.render("");
            let mat = if *materialized {
                "MATERIALIZED "
            } else {
                "NOT MATERIALIZED "
            };
            let sql = if *reuse {
                format!(
                    "WITH c1 AS {mat}(SELECT id, grp, COALESCE(val, 0) AS v FROM t1 WHERE {cond}), \
                     c2 AS (SELECT id, v * 2 AS v2 FROM c1) \
                     SELECT a.id, a.v, b.v2 FROM c1 a INNER JOIN c2 b ON a.id = b.id ORDER BY a.id ASC"
                )
            } else {
                format!(
                    "WITH c1 AS {mat}(SELECT id, grp, COALESCE(val, 0) AS v FROM t1 WHERE {cond}) \
                     SELECT id, grp, v FROM c1 ORDER BY id ASC"
                )
            };
            Some((sql, true))
        }
        QueryOp::WithRecursive { depth, union_all } => {
            let max_d = i64::from(*depth % 8) + 2;
            let op = if *union_all { "UNION ALL" } else { "UNION" };
            let sql = format!(
                "WITH RECURSIVE r(n, acc) AS (\
                 SELECT 1, 1 {op} SELECT n + 1, acc + n + 1 FROM r WHERE n < {max_d}\
                 ) SELECT n, acc FROM r ORDER BY n ASC"
            );
            Some((sql, true))
        }
        QueryOp::Window {
            pred,
            sliding,
            single_partition,
        } => {
            let where_clause = pred
                .as_ref()
                .map_or(String::new(), |p| format!(" WHERE {}", p.render("")));
            let part = if *single_partition {
                ""
            } else {
                "PARTITION BY grp "
            };
            let frame = if *sliding {
                " ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING"
            } else {
                ""
            };
            let sql = format!(
                "SELECT id, ROW_NUMBER() OVER ({part}ORDER BY val ASC NULLS LAST, id ASC) AS rn, \
                 SUM(val) OVER ({part}ORDER BY val ASC NULLS LAST, id ASC{frame}) AS wsum \
                 FROM t1{where_clause} ORDER BY id ASC"
            );
            Some((sql, true))
        }
        QueryOp::SetOp { kind } => {
            let op = match *kind % 4 {
                0 => "INTERSECT",
                1 => "EXCEPT",
                2 => "INTERSECT ALL",
                _ => "EXCEPT ALL",
            };
            let sql = format!(
                "SELECT grp AS k FROM t1 {op} SELECT t1_id AS k FROM t2 ORDER BY k ASC NULLS LAST"
            );
            Some((sql, true))
        }
        QueryOp::LateralJoin { pred } => {
            let where_clause = pred.as_ref().map_or(String::new(), |p| {
                let mut s = String::from(" WHERE ");
                p.render("a", &mut s);
                s
            });
            let sql = format!(
                "SELECT a.id, a.mood, l.top_score \
                 FROM t1 a LEFT JOIN LATERAL \
                 (SELECT b.score AS top_score FROM t2 b WHERE b.t1_id = a.id ORDER BY b.score DESC NULLS LAST, b.id ASC LIMIT 1) l ON TRUE\
                 {where_clause} ORDER BY a.id ASC"
            );
            Some((sql, true))
        }
        QueryOp::DistinctOn { desc } => {
            let dir = if *desc { "DESC" } else { "ASC" };
            let sql = format!(
                "SELECT DISTINCT ON (grp) grp, id, val, mood, dur FROM t1 \
                 ORDER BY grp ASC, val {dir} NULLS LAST, id ASC"
            );
            Some((sql, true))
        }
        QueryOp::RowConstructor { grp_rhs, val_rhs } => {
            let g = i64::from(*grp_rhs % 8);
            let v = i64::from(*val_rhs) % 40;
            let sql = format!(
                "SELECT id, grp, val, mood FROM t1 WHERE (grp, COALESCE(val, 0)) > ({g}, {v}) ORDER BY id ASC"
            );
            Some((sql, true))
        }
        QueryOp::FetchWithTies { lim } => {
            let n = usize::from(*lim % 6) + 1;
            let sql = format!(
                "SELECT id, grp, val FROM t1 ORDER BY grp ASC FETCH FIRST {n} ROWS WITH TIES"
            );
            Some((sql, false))
        }
        QueryOp::AllTypesAndTz { tz_idx } => {
            let tz = TIMEZONES[usize::from(*tz_idx) % TIMEZONES.len()];
            let sql = format!(
                "SELECT id, mood, tod, dur, ts_tz AT TIME ZONE '{tz}' AS local_ts, \
                 TO_CHAR(val, '€99') AS num_utf8, TO_CHAR(ts_tz, 'YYYY€MM') AS ts_utf8 \
                 FROM t1 ORDER BY id ASC"
            );
            Some((sql, true))
        }
        QueryOp::PrepareExecute { .. } => None,
    }
}

fn canonical_rows(rows: &QueryRows, ordered: bool) -> Vec<Vec<String>> {
    let mut out: Vec<Vec<String>> = (0..rows.len())
        .map(|i| {
            let r = rows.row(i);
            (0..rows.columns().len())
                .map(|c| match r.at(c) {
                    Some(Value::Float64(f)) if f.get().is_nan() => "NaN".to_owned(),
                    Some(Value::Float32(f)) if f.get().is_nan() => "NaN".to_owned(),
                    Some(v) => format!("{v:?}"),
                    None => "MISSING".to_owned(),
                })
                .collect()
        })
        .collect();
    if !ordered {
        out.sort();
    }
    out
}

/// Structure-aware SQL fuzzing entrypoint (`ADR-0011`, `ADR-0080`): decodes `data` into a
/// [`StructuredSqlProgram`] via [`arbitrary`], runs every statement against both a row-primary
/// and a column-primary + memory-capped in-memory [`Database`], and asserts exact differential
/// equivalence and zero leaked query-memory reservations.
pub fn fuzz_sql_structured_bytes(data: &[u8]) {
    let slice = &data[..data.len().min(MAX_FUZZ_BYTES)];
    let mut u = Unstructured::new(slice);
    let Ok(prog) = StructuredSqlProgram::arbitrary(&mut u) else {
        return;
    };

    let row_cfg = DatabaseConfig {
        storage: StorageKind::Row,
        workers: 0,
        query_memory_limit: None,
        ..DatabaseConfig::default()
    };
    let col_cfg = DatabaseConfig {
        storage: StorageKind::Column,
        workers: 0,
        query_memory_limit: Some(512 * 1024),
        ..DatabaseConfig::default()
    };
    let Ok(db_row) = Database::in_memory_with(row_cfg) else {
        return;
    };
    let Ok(db_col) = Database::in_memory_with(col_cfg) else {
        return;
    };

    for ddl in prog.render_setup() {
        let r1 = db_row.execute(&ddl);
        let r2 = db_col.execute(&ddl);
        assert_eq!(
            r1.is_ok(),
            r2.is_ok(),
            "DDL parity mismatch on `{ddl}`: row={r1:?} col={r2:?}"
        );
    }

    let mut conn_row = db_row.connect();
    let mut conn_col = db_col.connect();
    for op in prog.dml.iter().take(MAX_DML_OPS) {
        for stmt in render_dml(op) {
            let r1 = conn_row.execute(&stmt);
            let r2 = conn_col.execute(&stmt);
            assert_eq!(
                r1.is_ok(),
                r2.is_ok(),
                "DML parity mismatch on `{stmt}`: row={r1:?} col={r2:?}"
            );
        }
    }

    // Always verify the exhaustive `t_all_types` witness table across row vs column storage.
    let all_types_sql = "SELECT * FROM t_all_types ORDER BY id ASC";
    match (conn_row.query(all_types_sql), conn_col.query(all_types_sql)) {
        (Ok(rows1), Ok(rows2)) => {
            assert_eq!(
                canonical_rows(&rows1, true),
                canonical_rows(&rows2, true),
                "all-types differential mismatch"
            );
        }
        (a, b) => panic!("all-types query failed: row={a:?} col={b:?}"),
    }

    for q in prog.queries.iter().take(MAX_QUERIES) {
        if let QueryOp::AllTypesAndTz { tz_idx } = q {
            let tz = TIMEZONES[usize::from(*tz_idx) % TIMEZONES.len()];
            let set_tz = format!("SET TIME ZONE '{tz}'");
            assert_eq!(
                conn_row.execute(&set_tz).is_ok(),
                conn_col.execute(&set_tz).is_ok(),
                "SET TIME ZONE parity mismatch on `{set_tz}`"
            );
        }
        if let QueryOp::PrepareExecute { min_grp } = q {
            let g = i64::from(*min_grp % 8);
            let prep_sql = "PREPARE p_fuzz(INT) AS SELECT id, grp, val, mood FROM t1 WHERE grp >= $1 ORDER BY id ASC";
            let exec_sql = format!("EXECUTE p_fuzz({g})");
            let dealloc_sql = "DEALLOCATE p_fuzz";
            assert_eq!(
                conn_row.execute(prep_sql).is_ok(),
                conn_col.execute(prep_sql).is_ok()
            );
            let r1 = conn_row.query(&exec_sql);
            let r2 = conn_col.query(&exec_sql);
            let _ = conn_row.execute(dealloc_sql);
            let _ = conn_col.execute(dealloc_sql);
            assert_eq!(
                db_col.metrics().query_memory_used_bytes,
                0,
                "query memory leaked after `{exec_sql}`"
            );
            match (r1, r2) {
                (Ok(rows1), Ok(rows2)) => {
                    assert_eq!(
                        canonical_rows(&rows1, true),
                        canonical_rows(&rows2, true),
                        "PREPARE/EXECUTE differential mismatch on `{exec_sql}`"
                    );
                }
                (Ok(_), Err(Error::MemoryBudgetExceeded { .. })) | (Err(_), Err(_)) => {}
                (a, b) => panic!("PREPARE/EXECUTE error mismatch: row={a:?} col={b:?}"),
            }
            continue;
        }
        let Some((sql, ordered)) = render_query(q, prog.indexes.fts_t1_tag) else {
            continue;
        };
        let r1 = conn_row.query(&sql);
        let r2 = conn_col.query(&sql);
        assert_eq!(
            db_col.metrics().query_memory_used_bytes,
            0,
            "query memory leaked after `{sql}`"
        );
        match (r1, r2) {
            (Ok(rows1), Ok(rows2)) => {
                let c1 = canonical_rows(&rows1, ordered);
                let c2 = canonical_rows(&rows2, ordered);
                assert_eq!(
                    c1, c2,
                    "SQL differential mismatch on `{sql}` (row vs column+memory-limit)"
                );
            }
            (Ok(_), Err(Error::MemoryBudgetExceeded { .. })) => {
                // Tight memory cap legitimately rejected an oversized working set.
            }
            (Err(_), Err(_)) => {}
            (a, b) => {
                panic!("SQL error-status mismatch on `{sql}`: row={a:?} col={b:?}");
            }
        }
    }
}

/// Deterministic baseline seed corpus for the `sql_structured` fuzz target.
#[must_use]
pub fn seed_corpus_sql_structured() -> Vec<(&'static str, Vec<u8>)> {
    vec![
        (
            "sql_structured_seed_joins_aggs",
            vec![
                1, 1, 1, 1, 8, 0, 1, 2, 1, 10, 0, 1, 0, 1, 0, 2, 3, 1, 20, 1, 0, 1, 0, 0, 3, 2, 1,
                15, 2, 1, 2, 1, 1, 1, 1, 1, 12, 0, 1, 1, 2, 2, 1, 18, 1, 1, 2, 0, 1, 1, 1, 1, 3, 5,
                0, 0, 0, 1, 1, 2, 0, 1, 3, 0, 1, 4, 0, 5, 0, 5,
            ],
        ),
        (
            "sql_structured_seed_savepoints_ctes",
            vec![
                1, 0, 0, 1, 6, 5, 4, 1, 7, 1, 1, 5, 5, 2, 9, 0, 1, 0, 6, 2, 1, 11, 3, 0, 0, 0, 0,
                7, 2, 0, 4, 1, 2, 1, 1, 4, 6, 1, 8, 2, 0, 3, 1, 0, 1, 3, 0, 2, 0, 4, 0, 1,
            ],
        ),
        (
            "sql_structured_seed_nulls_fts_distinct",
            vec![
                0, 1, 1, 0, 7, 0, 0, 0, 0, 4, 1, 1, 1, 0, 1, 0, 1, 5, 5, 0, 2, 0, 0, 2, 1, 1, 30,
                4, 1, 0, 1, 2, 0, 1, 0, 0, 2, 3, 0, 0, 1, 5, 4, 4, 0, 1, 1, 1, 0, 5, 4, 8,
            ],
        ),
        (
            "sql_structured_seed_cte_dag_recursive_window",
            vec![
                1, 1, 0, 1, 4, 0, 1, 1, 1, 12, 0, 1, 0, 0, 2, 1, 1, 24, 1, 0, 1, 0, 3, 2, 1, 36, 2,
                1, 0, 1, 4, 1, 1, 15, 0, 4, 6, 0, 1, 1, 7, 5, 1, 8, 0, 1, 0, 9, 0, 9, 1,
            ],
        ),
        (
            "sql_structured_seed_lateral_distinct_on_ties_prepare",
            vec![
                1, 1, 1, 1, 1, 1, 6, 0, 1, 1, 1, 10, 0, 1, 0, 1, 0, 2, 2, 1, 20, 1, 0, 1, 1, 0, 3,
                1, 1, 30, 2, 1, 2, 0, 1, 1, 1, 1, 15, 0, 0, 5, 3, 6, 2, 10, 0, 11, 1, 12, 1, 5, 13,
                2, 14, 1, 15, 1,
            ],
        ),
    ]
}
