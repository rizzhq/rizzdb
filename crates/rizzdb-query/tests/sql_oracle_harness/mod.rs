//! Seed-driven (`rizzdb_seed`) template-based SQL differential oracle (multi-table evolved
//! schemas plus wide >4,096-row boundary tables) and adversarial never-panics / budget-enforcement
//! harness.
//!
//! Compares RizzDB row-primary (`RowStorage::Lsm`) and column-primary (`RowStorage::Column`)
//! tables — across memtable, `CHECKPOINT`, `ALTER TABLE ADD/DROP COLUMN`, secondary index builds
//! (`ORDERED`, scalar `BITMAP` with `BANDS`, `JSON BITMAP`, `FULLTEXT`), and `COMPACT TABLE` —
//! against:
//! 1. An unoptimized full-scan oracle (`ScanOnlyReader` over `RowStorage::Reference` with
//!    `Maintenance::Manual`, disabling all secondary index pushdowns, PK fast paths, zone maps, and
//!    `JsonShredded` subcolumns, and evaluating FTS through `fts_scan_fallback`).
//! 2. SQLite 3 (persistent Python `sqlite3` subprocess) for the portable relational SQL subset.
//!
//! Every query checks all output values, column names, `DataType`, PostgreSQL wire OIDs
//! (`DataType::pg_oid()`), `PreparedSql::describe` consistency, and `LIMIT 0` empty-result column
//! and wire-type preservation.

#![allow(clippy::unwrap_used)]

use std::io::{BufRead, BufReader, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rand::{RngExt, SeedableRng};
use rand_chacha::ChaCha8Rng;
use rizzdb_core::{
    Batch, Column, ColumnId, DataType, Error, IndexDef, Key, KeyRange, Result, Row, RowId,
    TableDef, TableId, Value, ValueRange,
};
use rizzdb_log::SimVfs;
use rizzdb_query::{
    Batches, QueryMemoryPool, Reader, ResultSet, execute_sql, execute_sql_in_txn,
    execute_sql_query, prepare_sql, with_query_control,
};
use rizzdb_txn::{Engine, EngineConfig, Maintenance, RowStorage, Txn};

const SQLITE_WORKER_PY: &str = r#"
import json, math, sqlite3, sys

def make_conn():
    c = sqlite3.connect(":memory:")
    c.execute("PRAGMA case_sensitive_like = ON")
    return c

conn = make_conn()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    req = json.loads(line)
    cmd = req["cmd"]
    try:
        if cmd == "reset":
            conn.close()
            conn = make_conn()
            print(json.dumps({"ok": True}), flush=True)
        elif cmd == "exec":
            conn.execute(req["sql"])
            print(json.dumps({"ok": True}), flush=True)
        elif cmd == "query":
            import re as _re
            def _pg_order_for_sqlite(q):
                out, i, n = [], 0, len(q)
                for m in _re.finditer(r"\bORDER\s+BY\s+", q, _re.I):
                    if m.start() < i:
                        continue
                    out.append(q[i:m.end()])
                    j, depth, items, start = m.end(), 0, [], m.end()
                    while j < n:
                        ch = q[j]
                        if ch == "(":
                            depth += 1
                        elif ch == ")":
                            if depth == 0:
                                break
                            depth -= 1
                        elif depth == 0:
                            if ch == ";":
                                break
                            if ch == ",":
                                items.append(q[start:j].strip())
                                start = j + 1
                            elif _re.match(r"(?i)(?:LIMIT|OFFSET|UNION|INTERSECT|EXCEPT)\b", q[j:]) and (j == m.end() or not q[j - 1].isalnum()):
                                break
                        j += 1
                    tail = q[start:j].strip()
                    if tail:
                        items.append(tail)
                    rewritten = []
                    for it in items:
                        if _re.search(r"\bNULLS\s+(FIRST|LAST)\s*$", it, _re.I):
                            rewritten.append(it)
                        elif _re.search(r"\bDESC\s*$", it, _re.I):
                            rewritten.append(it + " NULLS FIRST")
                        elif _re.search(r"\bASC\s*$", it, _re.I):
                            rewritten.append(it + " NULLS LAST")
                        else:
                            rewritten.append(it + " ASC NULLS LAST")
                    out.append(", ".join(rewritten))
                    if j < n and q[j].isalnum():
                        out.append(" ")
                    i = j
                out.append(q[i:])
                return "".join(out)
            cur = conn.execute(_pg_order_for_sqlite(req["sql"]))
            cols = [d[0] for d in (cur.description or [])]
            rows = []
            for r in cur.fetchall():
                out_row = []
                for v in r:
                    if v is None:
                        out_row.append(None)
                    elif isinstance(v, bool):
                        out_row.append(["i", 1 if v else 0])
                    elif isinstance(v, int):
                        out_row.append(["i", v])
                    elif isinstance(v, float):
                        if math.isnan(v) or math.isinf(v):
                            out_row.append(["s", str(v)])
                        else:
                            out_row.append(["f", 0.0 if v == 0.0 else v])
                    else:
                        out_row.append(["s", str(v)])
                rows.append(out_row)
            print(json.dumps({"ok": True, "cols": cols, "rows": rows}), flush=True)
    except Exception as exc:
        print(json.dumps({"ok": False, "err": str(exc)}), flush=True)
"#;

#[derive(Clone, Debug)]
enum SqliteCell {
    Null,
    Int(i64),
    Float(f64),
    Text(String),
}

pub struct SqliteOracle {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl SqliteOracle {
    #[allow(clippy::disallowed_methods)]
    pub fn spawn() -> Self {
        let mut child = Command::new("python3")
            .arg("-u")
            .arg("-c")
            .arg(SQLITE_WORKER_PY)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn python3 sqlite3 worker");
        let stdin = child.stdin.take().expect("sqlite worker stdin");
        let stdout = BufReader::new(child.stdout.take().expect("sqlite worker stdout"));
        Self {
            child,
            stdin,
            stdout,
        }
    }

    fn send(&mut self, json_line: &str) -> String {
        self.stdin
            .write_all(json_line.as_bytes())
            .expect("write sqlite request");
        self.stdin.write_all(b"\n").expect("write newline");
        self.stdin.flush().expect("flush sqlite request");
        let mut resp = String::new();
        let n = self
            .stdout
            .read_line(&mut resp)
            .expect("read sqlite response");
        assert!(n > 0, "sqlite worker exited unexpectedly");
        resp
    }

    pub fn reset(&mut self) {
        let resp = self.send(r#"{"cmd":"reset"}"#);
        assert!(
            resp.contains(r#""ok": true"#),
            "sqlite reset failed: {resp}"
        );
    }

    pub fn exec(&mut self, sql: &str) {
        let payload = format!(r#"{{"cmd":"exec","sql":{}}}"#, quote_json_str(sql));
        let resp = self.send(&payload);
        assert!(
            resp.contains(r#""ok": true"#),
            "sqlite exec failed on:\n{sql}\nresp: {resp}"
        );
    }

    fn query(&mut self, sql: &str) -> (usize, Vec<Vec<SqliteCell>>) {
        let payload = format!(r#"{{"cmd":"query","sql":{}}}"#, quote_json_str(sql));
        let resp = self.send(&payload);
        let parsed = rizzdb_core::Json::parse(resp.trim())
            .unwrap_or_else(|e| panic!("invalid JSON from sqlite worker: {e}\nraw: {resp}"));
        parse_sqlite_query_response(parsed.as_str(), sql)
    }
}

impl Drop for SqliteOracle {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn quote_json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Minimal recursive parser over canonical JSON emitted by `SQLITE_WORKER_PY` (zero extra deps).
fn parse_sqlite_query_response(raw: &str, sql: &str) -> (usize, Vec<Vec<SqliteCell>>) {
    struct J<'a> {
        b: &'a [u8],
        i: usize,
    }
    impl<'a> J<'a> {
        fn ws(&mut self) {
            while self.i < self.b.len() && self.b[self.i].is_ascii_whitespace() {
                self.i += 1;
            }
        }
        fn eat(&mut self, ch: u8) -> bool {
            self.ws();
            if self.b.get(self.i) == Some(&ch) {
                self.i += 1;
                true
            } else {
                false
            }
        }
        fn expect(&mut self, ch: u8) {
            assert!(
                self.eat(ch),
                "expected '{}' at {} in {}",
                ch as char,
                self.i,
                std::str::from_utf8(self.b).unwrap_or("<bad>")
            );
        }
        fn parse_str(&mut self) -> String {
            self.expect(b'"');
            let mut out = String::new();
            while self.i < self.b.len() {
                let c = self.b[self.i];
                self.i += 1;
                if c == b'"' {
                    return out;
                }
                if c == b'\\' {
                    let esc = self.b[self.i];
                    self.i += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'b' => out.push('\u{0008}'),
                        b'f' => out.push('\u{000c}'),
                        b'u' => {
                            let hex = std::str::from_utf8(&self.b[self.i..self.i + 4]).unwrap();
                            self.i += 4;
                            let code = u32::from_str_radix(hex, 16).unwrap();
                            out.push(char::from_u32(code).unwrap_or('\u{fffd}'));
                        }
                        other => out.push(other as char),
                    }
                } else {
                    // UTF-8 multi-byte sequence
                    self.i -= 1;
                    let s = std::str::from_utf8(&self.b[self.i..]).unwrap();
                    let ch = s.chars().next().unwrap();
                    out.push(ch);
                    self.i += ch.len_utf8();
                }
            }
            panic!("unterminated JSON string");
        }
        fn parse_num_str(&mut self) -> &'a str {
            self.ws();
            let start = self.i;
            while self.i < self.b.len()
                && matches!(
                    self.b[self.i],
                    b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E'
                )
            {
                self.i += 1;
            }
            std::str::from_utf8(&self.b[start..self.i]).unwrap()
        }
        fn parse_bool(&mut self) -> bool {
            self.ws();
            if self.b[self.i..].starts_with(b"true") {
                self.i += 4;
                true
            } else if self.b[self.i..].starts_with(b"false") {
                self.i += 5;
                false
            } else {
                panic!("expected bool at {}", self.i);
            }
        }
        fn parse_cell(&mut self) -> SqliteCell {
            self.ws();
            if self.b[self.i..].starts_with(b"null") {
                self.i += 4;
                return SqliteCell::Null;
            }
            self.expect(b'[');
            let tag = self.parse_str();
            self.expect(b',');
            let cell = match tag.as_str() {
                "i" => SqliteCell::Int(self.parse_num_str().parse::<i64>().unwrap()),
                "f" => SqliteCell::Float(self.parse_num_str().parse::<f64>().unwrap()),
                "s" => SqliteCell::Text(self.parse_str()),
                other => panic!("unknown cell tag {other:?}"),
            };
            self.expect(b']');
            cell
        }
    }

    let mut p = J {
        b: raw.as_bytes(),
        i: 0,
    };
    p.expect(b'{');
    let mut ok = false;
    let mut err_msg = String::new();
    let mut col_count = 0usize;
    let mut rows = Vec::new();
    loop {
        if p.eat(b'}') {
            break;
        }
        let key = p.parse_str();
        p.expect(b':');
        match key.as_str() {
            "ok" => ok = p.parse_bool(),
            "err" => err_msg = p.parse_str(),
            "cols" => {
                p.expect(b'[');
                if !p.eat(b']') {
                    loop {
                        let _ = p.parse_str();
                        col_count += 1;
                        if p.eat(b']') {
                            break;
                        }
                        p.expect(b',');
                    }
                }
            }
            "rows" => {
                p.expect(b'[');
                if !p.eat(b']') {
                    loop {
                        p.expect(b'[');
                        let mut r = Vec::new();
                        if !p.eat(b']') {
                            loop {
                                r.push(p.parse_cell());
                                if p.eat(b']') {
                                    break;
                                }
                                p.expect(b',');
                            }
                        }
                        rows.push(r);
                        if p.eat(b']') {
                            break;
                        }
                        p.expect(b',');
                    }
                }
            }
            other => panic!("unexpected JSON field {other:?}"),
        }
        let _ = p.eat(b',');
    }
    assert!(ok, "SQLite query failed: {err_msg}\nSQL: {sql}");
    (col_count, rows)
}

/// Unoptimized full-scan reader over `RowStorage::Reference` (`Maintenance::Manual`):
/// - Hides all `Ordered`, `Bitmap`, and `JsonBitmap` indexes so the planner never takes any index
///   or `JsonBitmapScan` path.
/// - Evaluates `get_by_pk`, `scan_range`, `table_columns`, and `table_columns_json` purely over
///   `Reader::scan` (`Row::slot`), bypassing key trees, zone maps, and `Encoding::JsonShredded`.
/// - Evaluates `fts_search` via `fts_scan_fallback` (since `Maintenance::Manual` keeps FTS indexes
///   in `Building` state).
struct ScanOnlyReader<'a, 'e>(&'a Txn<'e>);

impl Reader for ScanOnlyReader<'_, '_> {
    fn table_id(&self, name: &str) -> Result<TableId> {
        self.0.table_id(name)
    }

    fn table_def(&self, t: TableId) -> Result<std::sync::Arc<TableDef>> {
        Reader::table_def(self.0, t)
    }

    fn indexes_of(&self, t: TableId) -> Vec<IndexDef> {
        Reader::indexes_of(self.0, t)
            .into_iter()
            .filter(|idx| idx.is_fulltext())
            .collect()
    }

    fn scan(&self, t: TableId) -> Result<Vec<(RowId, Row)>> {
        Reader::scan(self.0, t)
    }

    fn get_by_pk(&self, t: TableId, key: &[Value]) -> Result<Option<(RowId, Row)>> {
        let def = self.table_def(t)?;
        let target = Key::encode(&def, key)?;
        for (id, row) in self.scan(t)? {
            if Key::of_row(&def, &row).as_ref() == Some(&target) {
                return Ok(Some((id, row)));
            }
        }
        Ok(None)
    }

    fn scan_range(&self, t: TableId, range: &KeyRange) -> Result<Vec<(RowId, Row)>> {
        let def = self.table_def(t)?;
        let mut matched: Vec<(Key, RowId, Row)> = Vec::new();
        for (id, row) in self.scan(t)? {
            if let Some(rk) = Key::of_row(&def, &row)
                && range.contains(&rk)
            {
                matched.push((rk, id, row));
            }
        }
        matched.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(matched.into_iter().map(|(_, id, row)| (id, row)).collect())
    }

    fn table_columns<'r>(
        &'r self,
        t: TableId,
        columns: &'r [ColumnId],
        filter: &'r [ValueRange],
    ) -> Result<Batches<'r>> {
        let def = self.table_def(t)?;
        let rows: Vec<(RowId, Row)> = self
            .scan(t)?
            .into_iter()
            .filter(|(_, row)| filter.iter().all(|f| f.matches(row.slot(&def, f.column))))
            .collect();
        let mut cols: Vec<Column> = columns
            .iter()
            .map(|c| Column::with_capacity(def.columns[c.index()].data_type, rows.len()))
            .collect();
        let mut row_ids = Vec::with_capacity(rows.len());
        for (id, row) in &rows {
            row_ids.push(*id);
            for (dst, c) in cols.iter_mut().zip(columns) {
                dst.push(row.slot(&def, *c));
            }
        }
        Ok(Box::new(std::iter::once(Ok(Batch {
            row_ids,
            columns: cols,
        }))))
    }

    fn fts_search(
        &self,
        index: &str,
        query: &str,
        within: Option<&rizzdb_txn::Candidates>,
        limit: usize,
    ) -> Result<rizzdb_txn::FtsHits> {
        Reader::fts_search(self.0, index, query, within, limit)
    }
}

struct DifferentialCluster {
    row_engine: Engine,
    col_engine: Engine,
    ref_engine: Engine,
}

impl DifferentialCluster {
    fn new(seed: u64) -> Self {
        let row_engine = Engine::create(
            Arc::new(SimVfs::new(seed ^ 0x1111)),
            EngineConfig {
                row_storage: RowStorage::Lsm,
                maintenance: Maintenance::Background { workers: 1 },
                ..Default::default()
            },
        )
        .unwrap();
        let col_engine = Engine::create(
            Arc::new(SimVfs::new(seed ^ 0x2222)),
            EngineConfig {
                row_storage: RowStorage::Column,
                maintenance: Maintenance::Background { workers: 1 },
                ..Default::default()
            },
        )
        .unwrap();
        let ref_engine = Engine::create(
            Arc::new(SimVfs::new(seed ^ 0x3333)),
            EngineConfig {
                row_storage: RowStorage::Reference,
                maintenance: Maintenance::Manual,
                ..Default::default()
            },
        )
        .unwrap();
        Self {
            row_engine,
            col_engine,
            ref_engine,
        }
    }

    fn exec_all(&self, sql: &str, sqlite: Option<&mut SqliteOracle>) {
        if let Some(sq) = sqlite {
            sq.exec(sql);
        }
        for (label, eng) in [
            ("row", &self.row_engine),
            ("col", &self.col_engine),
            ("ref", &self.ref_engine),
        ] {
            execute_sql(eng, sql)
                .unwrap_or_else(|e| panic!("[{label}] setup SQL failed: {e}\nSQL: {sql}"));
        }
    }

    fn settle_lsm(&self) {
        assert!(self.row_engine.settle(Duration::from_secs(15)).unwrap());
        assert!(self.col_engine.settle(Duration::from_secs(15)).unwrap());
    }

    fn verify_query(
        &self,
        seed: u64,
        phase: &str,
        sql: &str,
        ordered: bool,
        float_fuzzy: bool,
        sqlite: Option<&mut SqliteOracle>,
    ) {
        let ro_row = self.row_engine.begin_read_only();
        let ro_col = self.col_engine.begin_read_only();
        let ro_ref_tx = self.ref_engine.begin_read_only();
        let ro_scan = ScanOnlyReader(&ro_ref_tx);

        let prepared = prepare_sql(sql).unwrap_or_else(|e| {
            panic!("seed={seed} [{phase}] prepare_sql failed: {e}\nSQL: {sql}")
        });
        let desc_row = prepared
            .describe(&ro_row)
            .unwrap_or_else(|e| panic!("seed={seed} [{phase}] describe failed: {e}\nSQL: {sql}"));

        let rs_row = prepared.query(&ro_row, &[]).unwrap_or_else(|e| {
            panic!("seed={seed} [{phase}] row_engine query failed: {e}\nSQL: {sql}")
        });
        let rs_col = execute_sql_query(&ro_col, sql).unwrap_or_else(|e| {
            panic!("seed={seed} [{phase}] col_engine query failed: {e}\nSQL: {sql}")
        });
        let rs_scan = execute_sql_query(&ro_scan, sql).unwrap_or_else(|e| {
            panic!("seed={seed} [{phase}] scan_oracle query failed: {e}\nSQL: {sql}")
        });

        // 1. Output column names, DataTypes, and PostgreSQL wire OIDs must match across all 3 paths.
        assert_eq!(
            rs_row.columns(),
            rs_col.columns(),
            "seed={seed} [{phase}] row vs column schema mismatch on:\n{sql}"
        );
        assert_eq!(
            rs_row.columns(),
            rs_scan.columns(),
            "seed={seed} [{phase}] row vs scan_oracle schema mismatch on:\n{sql}"
        );
        let oids_row: Vec<i32> = rs_row.columns().iter().map(|(_, dt)| dt.pg_oid()).collect();
        let oids_col: Vec<i32> = rs_col.columns().iter().map(|(_, dt)| dt.pg_oid()).collect();
        assert_eq!(oids_row, oids_col);
        if let Some(desc_cols) = &desc_row.columns {
            assert_eq!(
                desc_cols.len(),
                rs_row.columns().len(),
                "seed={seed} [{phase}] describe column count mismatch on:\n{sql}"
            );
            for ((d_name, d_ty), (r_name, r_ty)) in desc_cols.iter().zip(rs_row.columns()) {
                assert_eq!(
                    d_name, r_name,
                    "seed={seed} [{phase}] describe column name mismatch on:\n{sql}"
                );
                assert_eq!(
                    d_ty.pg_oid(),
                    r_ty.pg_oid(),
                    "seed={seed} [{phase}] describe wire OID mismatch ({d_ty:?} vs {r_ty:?}) on:\n{sql}"
                );
            }
        }

        // 2. Empty / LIMIT 0 result must preserve exact column names, DataTypes, and wire OIDs.
        let lim0_sql = make_limit_zero_sql(sql);
        let rs_lim0_row = execute_sql_query(&ro_row, &lim0_sql).unwrap_or_else(|e| {
            panic!("seed={seed} [{phase}] LIMIT 0 failed on row_engine: {e}\nSQL: {lim0_sql}")
        });
        let rs_lim0_col = execute_sql_query(&ro_col, &lim0_sql).unwrap_or_else(|e| {
            panic!("seed={seed} [{phase}] LIMIT 0 failed on col_engine: {e}\nSQL: {lim0_sql}")
        });
        assert_eq!(rs_lim0_row.row_count(), 0);
        assert_eq!(rs_lim0_col.row_count(), 0);
        assert_eq!(
            rs_lim0_row.columns(),
            rs_row.columns(),
            "seed={seed} [{phase}] LIMIT 0 altered column types on row_engine:\n{lim0_sql}"
        );
        assert_eq!(
            rs_lim0_col.columns(),
            rs_col.columns(),
            "seed={seed} [{phase}] LIMIT 0 altered column types on col_engine:\n{lim0_sql}"
        );

        // 3. Compare output rows across RizzRow, RizzColumn, and ScanOnlyReader.
        assert_result_sets_match(
            seed,
            phase,
            sql,
            "row vs col",
            &rs_row,
            &rs_col,
            ordered,
            float_fuzzy,
        );
        assert_result_sets_match(
            seed,
            phase,
            sql,
            "row vs scan_oracle",
            &rs_row,
            &rs_scan,
            ordered,
            float_fuzzy,
        );

        // 4. Cross-check against SQLite 3 (both full query and LIMIT 0 column arity).
        if let Some(sq) = sqlite {
            let (sq_cols, sq_rows) = sq.query(sql);
            assert_eq!(
                sq_cols,
                rs_row.columns().len(),
                "seed={seed} [{phase}] SQLite column count mismatch on:\n{sql}"
            );
            let (sq_lim0_cols, sq_lim0_rows) = sq.query(&lim0_sql);
            assert_eq!(sq_lim0_cols, rs_row.columns().len());
            assert!(sq_lim0_rows.is_empty());
            assert_matches_sqlite(seed, phase, sql, &rs_row, &sq_rows, ordered);
        }
    }
}

fn make_limit_zero_sql(sql: &str) -> String {
    if let Some(idx) = sql.rfind(" LIMIT ") {
        format!("{} LIMIT 0", &sql[..idx])
    } else {
        format!("{sql} LIMIT 0")
    }
}

#[allow(clippy::too_many_arguments)]
fn assert_result_sets_match(
    seed: u64,
    phase: &str,
    sql: &str,
    label: &str,
    a: &ResultSet,
    b: &ResultSet,
    ordered: bool,
    float_fuzzy: bool,
) {
    let mut rows_a = a.to_rows();
    let mut rows_b = b.to_rows();
    assert_eq!(
        rows_a.len(),
        rows_b.len(),
        "seed={seed} [{phase}] ({label}) row count mismatch ({} vs {}) on:\n{sql}\nA={rows_a:?}\nB={rows_b:?}",
        rows_a.len(),
        rows_b.len()
    );
    if !ordered {
        rows_a.sort();
        rows_b.sort();
    }
    for (r_idx, (ra, rb)) in rows_a.iter().zip(&rows_b).enumerate() {
        for (c_idx, (va, vb)) in ra.iter().zip(rb).enumerate() {
            let eq = match (va, vb) {
                (Value::Float64(fa), Value::Float64(fb)) if float_fuzzy => {
                    let x = fa.get();
                    let y = fb.get();
                    (x - y).abs() <= 1e-5 * (1.0 + x.abs().max(y.abs()))
                }
                _ => va == vb,
            };
            assert!(
                eq,
                "seed={seed} [{phase}] ({label}) mismatch at row {r_idx} col {c_idx} ({:?}):\n  A={va:?}\n  B={vb:?}\nSQL: {sql}",
                a.columns()[c_idx]
            );
        }
    }
}

fn canonical_cell_key(v: &Value) -> String {
    match v {
        Value::Null => "0:NULL".to_owned(),
        Value::Bool(b) => format!("1:{}", i32::from(*b)),
        Value::Int64(n) => format!("2:{n:020}"),
        Value::Float64(f) => format!("3:{:.8}", if f.get() == 0.0 { 0.0 } else { f.get() }),
        Value::Text(s) => format!("4:{s}"),
        other => format!("9:{other:?}"),
    }
}

fn canonical_sqlite_cell_key(c: &SqliteCell, expected_dt: DataType) -> String {
    match (c, expected_dt) {
        (SqliteCell::Null, _) => "0:NULL".to_owned(),
        (SqliteCell::Int(n), DataType::Bool) => format!("1:{n}"),
        (SqliteCell::Int(n), DataType::Float64) => format!("3:{:.8}", *n as f64),
        (SqliteCell::Int(n), _) => format!("2:{n:020}"),
        (SqliteCell::Float(f), _) => format!("3:{:.8}", if *f == 0.0 { 0.0 } else { *f }),
        (SqliteCell::Text(s), _) => format!("4:{s}"),
    }
}

fn assert_matches_sqlite(
    seed: u64,
    phase: &str,
    sql: &str,
    rizz: &ResultSet,
    sq_rows: &[Vec<SqliteCell>],
    ordered: bool,
) {
    let mut r_rows = rizz.to_rows();
    assert_eq!(
        r_rows.len(),
        sq_rows.len(),
        "seed={seed} [{phase}] RizzDB vs SQLite row count mismatch ({} vs {}) on:\n{sql}\nRizzDB={r_rows:?}\nSQLite={sq_rows:?}",
        r_rows.len(),
        sq_rows.len()
    );
    let cols = rizz.columns();
    let mut s_rows = sq_rows.to_vec();
    if !ordered {
        r_rows.sort_by(|a, b| {
            let ka: Vec<String> = a.iter().map(canonical_cell_key).collect();
            let kb: Vec<String> = b.iter().map(canonical_cell_key).collect();
            ka.cmp(&kb)
        });
        s_rows.sort_by(|a, b| {
            let ka: Vec<String> = a
                .iter()
                .enumerate()
                .map(|(i, c)| canonical_sqlite_cell_key(c, cols[i].1))
                .collect();
            let kb: Vec<String> = b
                .iter()
                .enumerate()
                .map(|(i, c)| canonical_sqlite_cell_key(c, cols[i].1))
                .collect();
            ka.cmp(&kb)
        });
    }
    for (r_idx, (rr, sr)) in r_rows.iter().zip(&s_rows).enumerate() {
        for (c_idx, (rv, sv)) in rr.iter().zip(sr).enumerate() {
            let dt = cols[c_idx].1;
            let ok = match (rv, sv, dt) {
                (Value::Null, SqliteCell::Null, _) => true,
                (Value::Bool(b), SqliteCell::Int(n), DataType::Bool) => i64::from(*b) == *n,
                (Value::Int64(a), SqliteCell::Int(b), DataType::Int64) => a == b,
                (Value::Float64(a), SqliteCell::Float(b), DataType::Float64) => {
                    (a.get() - *b).abs() <= 1e-6 * (1.0 + a.get().abs().max(b.abs()))
                }
                (Value::Float64(a), SqliteCell::Int(b), DataType::Float64) => {
                    (a.get() - (*b as f64)).abs() <= 1e-6 * (1.0 + (*b as f64).abs())
                }
                (Value::Text(a), SqliteCell::Text(b), DataType::Text) => a.as_ref() == b.as_str(),
                _ => false,
            };
            assert!(
                ok,
                "seed={seed} [{phase}] RizzDB vs SQLite cell mismatch at row {r_idx} col {c_idx} ({:?}):\n  RizzDB={rv:?}\n  SQLite={sv:?}\nSQL: {sql}",
                cols[c_idx]
            );
        }
    }
}

#[derive(Clone, Copy)]
struct SchemaState {
    evolved: bool,
}

const REGIONS: &[&str] = &["eu", "us", "apac", "latam"];
const STATUSES: &[&str] = &["paid", "shipped", "cancelled", "pending"];
const NAMES: &[&str] = &[
    "Alice", "Bob", "Carol", "Dave", "Eve", "Frank", "Grace", "Heidi",
];
const FTS_WORDS: &[&str] = &[
    "quantum",
    "oled",
    "ultrabook",
    "camera",
    "mechanical",
    "wireless",
    "nvme",
    "studio",
];

fn random_json_literal(rng: &mut ChaCha8Rng, idx: usize) -> String {
    if rng.random_range(0..8) == 0 {
        return "NULL".to_owned();
    }
    let tag = ["pro", "air", "max", "lite"][rng.random_range(0..4)];
    let ram = [8, 16, 32, 64][rng.random_range(0..4)];
    let oled = if rng.random_bool(0.5) {
        "true"
    } else {
        "false"
    };
    // Exercise non-canonical -0.0 alongside +0.0 and finite floats (ADR-0049).
    let delta = match idx % 5 {
        0 => "-0.0",
        1 => "0.0",
        2 => "1.5",
        3 => "-2.25",
        _ => "4.75",
    };
    // Exercise u64 > i64::MAX alongside small integers (ADR-0049).
    let uid = match idx % 4 {
        0 => "18446744073709551615",
        1 => "9223372036854775808",
        2 => "42",
        _ => "10000000000000000001",
    };
    // Exercise mixed-type path `flex` across rows so JsonShredded must spill or reconcile residual.
    let flex = match idx % 4 {
        0 => "7".to_owned(),
        1 => "\"seven\"".to_owned(),
        2 => "true".to_owned(),
        _ => "null".to_owned(),
    };
    let kw = FTS_WORDS[rng.random_range(0..FTS_WORDS.len())];
    let arr = match idx % 3 {
        0 => format!("[\"{kw}\",\"{tag}\"]"),
        1 => "[]".to_owned(),
        _ => "[1,2,3]".to_owned(),
    };
    let doc = format!(
        "{{\"tag\":\"{tag}\",\"hw\":{{\"ram\":{ram},\"oled\":{oled}}},\"delta\":{delta},\"uid\":{uid},\"flex\":{flex},\"notes\":\"{kw} spec\",\"arr\":{arr}}}"
    );
    format!("JSON '{}'", doc.replace('\'', "''"))
}

fn random_decimal_s2(rng: &mut ChaCha8Rng) -> String {
    if rng.random_range(0..7) == 0 {
        return "NULL".to_owned();
    }
    let whole = rng.random_range(-120i64..=350);
    let frac = rng.random_range(0..100u32);
    if whole < 0 {
        format!("DECIMAL '-{}.{frac:02}'", -whole)
    } else {
        format!("DECIMAL '{whole}.{frac:02}'")
    }
}

fn random_decimal_s4(rng: &mut ChaCha8Rng) -> String {
    if rng.random_range(0..7) == 0 {
        return "NULL".to_owned();
    }
    let whole = rng.random_range(-50i64..=200);
    let frac = rng.random_range(0..10_000u32);
    if whole < 0 {
        format!("DECIMAL '-{}.{frac:04}'", -whole)
    } else {
        format!("DECIMAL '{whole}.{frac:04}'")
    }
}

fn gen_portable_predicate(
    rng: &mut ChaCha8Rng,
    alias: &str,
    is_orders: bool,
    state: SchemaState,
    depth: usize,
) -> String {
    let p = |col: &str| {
        if alias.is_empty() {
            col.to_owned()
        } else {
            format!("{alias}.{col}")
        }
    };
    if depth == 0 || rng.random_range(0..3) == 0 {
        if is_orders {
            match rng.random_range(0..9) {
                0 => {
                    let st = STATUSES[rng.random_range(0..STATUSES.len())];
                    let op = if rng.random_bool(0.7) { "=" } else { "<>" };
                    format!("{} {op} '{st}'", p("status"))
                }
                1 => {
                    let lo = rng.random_range(0..6);
                    let hi = lo + rng.random_range(1..6);
                    let neg = if rng.random_bool(0.3) { "NOT " } else { "" };
                    format!("{} {neg}BETWEEN {lo} AND {hi}", p("qty"))
                }
                2 => {
                    let a = rng.random_range(1..8);
                    let b = rng.random_range(1..8);
                    let null_tail = if rng.random_bool(0.35) { ", NULL" } else { "" };
                    let neg = if rng.random_bool(0.35) { "NOT " } else { "" };
                    format!("{} {neg}IN ({a}, {b}{null_tail})", p("qty"))
                }
                3 => {
                    let col = ["cust_id", "status", "qty", "discount"][rng.random_range(0..4)];
                    let neg = if rng.random_bool(0.5) { " NOT" } else { "" };
                    format!("{} IS{neg} NULL", p(col))
                }
                4 => {
                    let thr = rng.random_range(20..250);
                    let op = [">=", "<", ">", "<="][rng.random_range(0..4)];
                    format!("{} {op} {thr}", p("unit_cents"))
                }
                5 => {
                    let pat = ["p%", "%e%", "_a%"][rng.random_range(0..3)];
                    let neg = if rng.random_bool(0.3) { "NOT " } else { "" };
                    format!("{} {neg}LIKE '{pat}'", p("status"))
                }
                6 if state.evolved => {
                    let thr = rng.random_range(25..90);
                    format!("{} >= {thr}", p("shipping_cents"))
                }
                7 => {
                    let thr = rng.random_range(30..180);
                    format!("COALESCE({}, 0) * {} >= {thr}", p("qty"), p("unit_cents"))
                }
                _ => "1 = 1".to_owned(),
            }
        } else {
            match rng.random_range(0..8) {
                0 => {
                    let reg = REGIONS[rng.random_range(0..REGIONS.len())];
                    format!("{} = '{reg}'", p("region"))
                }
                1 => {
                    let b = if rng.random_bool(0.5) {
                        "true"
                    } else {
                        "false"
                    };
                    format!("{} = {b}", p("active"))
                }
                2 => {
                    let thr = rng.random_range(-10..80);
                    let op = [">=", "<=", ">", "<", "<>"][rng.random_range(0..5)];
                    format!("{} {op} {thr}", p("score"))
                }
                3 => {
                    let neg = if rng.random_bool(0.5) { " NOT" } else { "" };
                    let col = if state.evolved && rng.random_bool(0.4) {
                        "note"
                    } else {
                        "region"
                    };
                    format!("{} IS{neg} NULL", p(col))
                }
                4 => {
                    let pat = ["A%", "%e", "%a%"][rng.random_range(0..3)];
                    let neg = if rng.random_bool(0.3) { "NOT " } else { "" };
                    format!("{} {neg}LIKE '{pat}'", p("name"))
                }
                5 if state.evolved => {
                    let thr = rng.random_range(10..40);
                    format!("{} + COALESCE({}, 0) >= {thr}", p("bonus"), p("score"))
                }
                6 => {
                    let a = REGIONS[rng.random_range(0..REGIONS.len())];
                    let b = REGIONS[rng.random_range(0..REGIONS.len())];
                    format!("{} IN ('{a}', '{b}')", p("region"))
                }
                _ => format!("LENGTH({}) >= 3", p("name")),
            }
        }
    } else {
        match rng.random_range(0..3) {
            0 => format!(
                "({} AND {})",
                gen_portable_predicate(rng, alias, is_orders, state, depth - 1),
                gen_portable_predicate(rng, alias, is_orders, state, depth - 1)
            ),
            1 => format!(
                "({} OR {})",
                gen_portable_predicate(rng, alias, is_orders, state, depth - 1),
                gen_portable_predicate(rng, alias, is_orders, state, depth - 1)
            ),
            _ => format!(
                "(NOT ({}))",
                gen_portable_predicate(rng, alias, is_orders, state, depth - 1)
            ),
        }
    }
}

/// Generates a portable relational SQL query `(sql, ordered)` supported identically by RizzDB and
/// SQLite 3.
fn gen_portable_query(rng: &mut ChaCha8Rng, state: SchemaState) -> (String, bool) {
    match rng.random_range(0..10) {
        // 0: Single-table `orders` projection with CASE / COALESCE / NULLIF / arithmetic / LIMIT / OFFSET
        0 => {
            let pred = if rng.random_range(0..10) == 0 {
                "1 = 0".to_owned()
            } else {
                gen_portable_predicate(rng, "", true, state, 2)
            };
            let extra_col = if state.evolved {
                ", shipping_cents, COALESCE(tag, 'none') AS tg"
            } else {
                ""
            };
            let dir = if rng.random_bool(0.5) { "ASC" } else { "DESC" };
            let lim = match rng.random_range(0..4) {
                0 => " LIMIT 0".to_owned(),
                1 => format!(
                    " LIMIT {} OFFSET {}",
                    rng.random_range(1..8),
                    rng.random_range(0..4)
                ),
                2 => format!(" LIMIT {}", rng.random_range(1..12)),
                _ => String::new(),
            };
            let sql = format!(
                "SELECT id, COALESCE(status, 'unknown') AS st, \
                 COALESCE(qty, 0) * unit_cents AS gross, \
                 NULLIF(qty, 2) AS q_nif, \
                 CASE WHEN unit_cents >= 120 THEN 'high' WHEN unit_cents >= 50 THEN 'mid' ELSE 'low' END AS tier\
                 {extra_col} \
                 FROM orders WHERE {pred} ORDER BY unit_cents {dir}, id ASC{lim}"
            );
            (sql, true)
        }
        // 1: Single-table `customers` with simple CASE, string funcs, ABS, ORDER BY ordinal
        1 => {
            let pred = gen_portable_predicate(rng, "", false, state, 2);
            let bonus_expr = if state.evolved {
                "bonus + COALESCE(score, 0)"
            } else {
                "COALESCE(score, 0)"
            };
            let dir = if rng.random_bool(0.5) { "ASC" } else { "DESC" };
            let sql = format!(
                "SELECT id, UPPER(SUBSTR(name, 1, 3)) AS prefix, \
                 CASE region WHEN 'eu' THEN 10 WHEN 'us' THEN 20 ELSE 0 END AS reg_code, \
                 ABS({bonus_expr} - 25) AS dist, active \
                 FROM customers WHERE {pred} ORDER BY 4 {dir}, 1 ASC"
            );
            (sql, true)
        }
        // 2: `GROUP BY` + `COUNT(DISTINCT)` + `SUM` + `AVG` + `MIN` + `MAX` + optional `HAVING`
        2 => {
            let pred = gen_portable_predicate(rng, "", true, state, 1);
            let having = if rng.random_bool(0.6) {
                format!(" HAVING COUNT(*) >= {}", rng.random_range(1..4))
            } else {
                String::new()
            };
            let sql = format!(
                "SELECT status, COUNT(*) AS cnt, COUNT(DISTINCT cust_id) AS uniq_c, \
                 SUM(unit_cents) AS sum_u, AVG(unit_cents) AS avg_u, MIN(qty) AS min_q, MAX(unit_cents) AS max_u \
                 FROM orders WHERE {pred} GROUP BY status{having} ORDER BY status ASC"
            );
            (sql, true)
        }
        // 3: `INNER JOIN` across evolved `customers` and `orders` (post-ADD/DROP COLUMN hazard!)
        3 => {
            let cp = gen_portable_predicate(rng, "c", false, state, 1);
            let op = gen_portable_predicate(rng, "o", true, state, 1);
            let evolved_sum = if state.evolved {
                "c.bonus + o.shipping_cents"
            } else {
                "o.unit_cents"
            };
            let sql = format!(
                "SELECT c.id AS cid, c.name, o.id AS oid, o.status, {evolved_sum} AS extra_val \
                 FROM customers c INNER JOIN orders o ON c.id = o.cust_id \
                 WHERE ({cp}) AND ({op}) \
                 ORDER BY c.id ASC, o.id DESC LIMIT 15"
            );
            (sql, true)
        }
        // 4: `LEFT JOIN` with `ON` conjuncts and right-NULL handling (`COALESCE`, `IS NULL`, `GROUP BY`)
        4 => {
            let st = STATUSES[rng.random_range(0..STATUSES.len())];
            let cp = gen_portable_predicate(rng, "c", false, state, 1);
            if rng.random_bool(0.5) {
                let evolved_proj = if state.evolved {
                    "COALESCE(o.shipping_cents, c.bonus)"
                } else {
                    "COALESCE(o.unit_cents, -1)"
                };
                let sql = format!(
                    "SELECT c.id, c.name, COALESCE(o.status, 'none') AS ost, {evolved_proj} AS eff \
                     FROM customers c LEFT JOIN orders o ON c.id = o.cust_id AND o.status = '{st}' \
                     WHERE {cp} ORDER BY c.id ASC, o.id ASC"
                );
                (sql, true)
            } else {
                let sql = format!(
                    "SELECT c.region, COUNT(*) AS rows_n, COUNT(o.id) AS matched_n, \
                     COALESCE(SUM(o.unit_cents), 0) AS rev \
                     FROM customers c LEFT JOIN orders o ON c.id = o.cust_id AND o.status = '{st}' \
                     WHERE {cp} GROUP BY c.region ORDER BY c.region ASC"
                );
                (sql, true)
            }
        }
        // 5: Bounded `CROSS JOIN` with cross-table predicate
        5 => {
            let sql = if state.evolved {
                "SELECT c.id, o.id, c.bonus + o.shipping_cents AS tot \
                 FROM customers c CROSS JOIN orders o \
                 WHERE c.id <= 4 AND o.id <= 105 AND COALESCE(c.score, 0) < o.unit_cents \
                 ORDER BY c.id ASC, o.id ASC"
                    .to_owned()
            } else {
                "SELECT c.id, o.id, o.unit_cents - COALESCE(c.score, 0) AS diff \
                 FROM customers c CROSS JOIN orders o \
                 WHERE c.id <= 4 AND o.id <= 105 AND c.active = true \
                 ORDER BY c.id ASC, o.id ASC"
                    .to_owned()
            };
            (sql, true)
        }
        // 6: Chained `WITH` CTEs + `JOIN`
        6 => {
            let min_cents = rng.random_range(20..120);
            let sql = format!(
                "WITH filtered_orders (cid, cents) AS ( \
                     SELECT cust_id, unit_cents FROM orders WHERE cust_id IS NOT NULL AND unit_cents >= {min_cents} \
                 ), cust_totals (cid, cnt, total_cents) AS ( \
                     SELECT cid, COUNT(*), SUM(cents) FROM filtered_orders GROUP BY cid \
                 ) \
                 SELECT c.name, ct.cnt, ct.total_cents \
                 FROM customers c INNER JOIN cust_totals ct ON c.id = ct.cid \
                 ORDER BY ct.total_cents DESC, c.name ASC"
            );
            (sql, true)
        }
        // 7: `[NOT] IN (SELECT ...)` subquery (exercising NULLs in subquery & empty subqueries!)
        7 => {
            let st = STATUSES[rng.random_range(0..STATUSES.len())];
            let neg = if rng.random_bool(0.5) { "NOT " } else { "" };
            let exclude_nulls = match rng.random_range(0..3) {
                0 => " AND cust_id IS NOT NULL",
                1 => " AND 1 = 0", // empty subquery!
                _ => "",           // may contain NULL cust_id (3VL NOT IN!)
            };
            let sql = format!(
                "SELECT id, name, region FROM customers \
                 WHERE id {neg}IN (SELECT cust_id FROM orders WHERE status = '{st}'{exclude_nulls}) \
                 ORDER BY id ASC"
            );
            (sql, true)
        }
        // 8: `[NOT] EXISTS (SELECT ...)` and scalar subquery `(SELECT MAX/MIN(...))`
        8 => {
            let st = if rng.random_bool(0.25) {
                "nonexistent_status"
            } else {
                STATUSES[rng.random_range(0..STATUSES.len())]
            };
            let neg = if rng.random_bool(0.4) { "NOT " } else { "" };
            let agg = if rng.random_bool(0.5) { "MAX" } else { "MIN" };
            let sql = format!(
                "SELECT id, unit_cents, (SELECT {agg}(score) FROM customers WHERE active = true) AS ref_score \
                 FROM orders \
                 WHERE {neg}EXISTS (SELECT id FROM orders WHERE status = '{st}') \
                 AND unit_cents >= COALESCE((SELECT MIN(unit_cents) FROM orders WHERE status = '{st}'), 0) \
                 ORDER BY id ASC"
            );
            (sql, true)
        }
        // 9: Derived-table subquery + `SELECT DISTINCT`
        _ => {
            let pred = gen_portable_predicate(rng, "", false, state, 1);
            let sql = format!(
                "SELECT DISTINCT sub.reg, sub.act FROM ( \
                     SELECT COALESCE(region, 'none') AS reg, active AS act FROM customers WHERE {pred} \
                 ) AS sub ORDER BY sub.reg ASC, sub.act ASC"
            );
            (sql, true)
        }
    }
}

/// Generates a RizzDB typed-extension query `(sql, ordered, float_fuzzy)` exercising mixed-scale
/// `Decimal`, `JSON` (`u64 > i64::MAX`, `-0.0`, nested objects/arrays, mixed-type paths, dot-path
/// sugar, `CAST`), and `FTS` / `bm25()`.
/// A statement whose values are typed by expression rules: decimal arithmetic across scales,
/// aggregates over products and quotients, `ROUND`, casts, and `CASE` / `COALESCE` / `GREATEST` /
/// `LEAST` / `NULLIF` mixing untyped literals with typed branches (integral literals, valid
/// beside integer and decimal operands alike). The type and value agreement
/// oracle checks every one against its description.
fn gen_typed_expr_query(rng: &mut ChaCha8Rng, state: SchemaState) -> (String, bool, bool) {
    let third = if state.evolved { "fee_s3" } else { "price_s2" };
    let operand = |rng: &mut ChaCha8Rng| -> String {
        [
            "price_s2",
            "tax_s4",
            third,
            "id",
            "DECIMAL '1.5'",
            "2.125",
            "3",
            "(price_s2 * tax_s4)",
        ][rng.random_range(0..8)]
        .to_owned()
    };
    // `numeric_only`: the argument of an aggregate (no cast to text).
    let expr = |rng: &mut ChaCha8Rng, numeric_only: bool| -> String {
        let (a, b) = (operand(rng), operand(rng));
        match rng.random_range(0..10) {
            0 => format!("{a} + {b}"),
            1 => format!("{a} - {b}"),
            2 => format!("{a} * {b}"),
            3 => format!("{a} / NULLIF({b}, 0)"),
            4 => format!("ROUND({a} * {b}, {})", rng.random_range(0..4)),
            5 => format!("CASE WHEN id % 2 = 0 THEN {a} ELSE '7' END"),
            6 => format!("COALESCE({a}, '0', {b})"),
            7 => format!(
                "{}({a}, {b}, '1')",
                ["GREATEST", "LEAST"][rng.random_range(0..2)]
            ),
            8 => format!("NULLIF({a}, '2')"),
            _ => format!(
                "CAST({a} AS {})",
                ["NUMERIC", "NUMERIC(20, 3)", "FLOAT8", "TEXT"]
                    [rng.random_range(0..if numeric_only { 3 } else { 4 })]
            ),
        }
    };
    if rng.random_bool(0.5) {
        let (e1, e2) = (expr(rng, false), expr(rng, false));
        let sql = format!(
            "SELECT id, {e1} AS t1, {e2} AS t2 FROM catalog \
             WHERE price_s2 IS NOT NULL ORDER BY id ASC"
        );
        (sql, true, false)
    } else {
        let e = expr(rng, true);
        let agg = ["SUM", "AVG", "MIN", "MAX"][rng.random_range(0..4)];
        let sql = format!(
            "SELECT grp, {agg}({e}) AS a1, AVG(price_s2 * tax_s4) AS a2, \
             SUM(price_s2 / NULLIF(tax_s4, 0)) AS a3 FROM catalog \
             GROUP BY grp ORDER BY grp ASC"
        );
        // Float averages and casts to float compare within tolerance.
        (sql, true, true)
    }
}

fn gen_extension_query(
    rng: &mut ChaCha8Rng,
    state: SchemaState,
    has_fts: bool,
) -> (String, bool, bool) {
    if rng.random_bool(0.35) {
        return gen_typed_expr_query(rng, state);
    }
    let choice_cap = if has_fts { 9 } else { 6 };
    match rng.random_range(0..choice_cap) {
        // 0: Mixed-scale Decimal in CASE, COALESCE, NULLIF, and WHERE comparison
        0 => {
            let third_scale = if state.evolved {
                ", COALESCE(price_s2, fee_s3, tax_s4) AS tri_scale"
            } else {
                ""
            };
            let thr =
                ["DECIMAL '10.5'", "DECIMAL '50.2500'", "DECIMAL '-5.00'"][rng.random_range(0..3)];
            let sql = format!(
                "SELECT id, grp, \
                 CASE WHEN price_s2 >= {thr} THEN price_s2 ELSE tax_s4 END AS chosen_dec, \
                 COALESCE(tax_s4, price_s2) AS coal_dec, \
                 NULLIF(price_s2, {thr}) AS nif_dec{third_scale} \
                 FROM catalog WHERE price_s2 IS NOT NULL OR tax_s4 IS NOT NULL \
                 ORDER BY id ASC"
            );
            (sql, true, false)
        }
        // 1: Mixed-scale Decimal aggregates (`SUM`, `MIN`, `MAX`) + `IN (SELECT ...)`
        1 => {
            let g = ["hw", "acc", "sw"][rng.random_range(0..3)];
            let neg = if rng.random_bool(0.4) { "NOT " } else { "" };
            let sql = format!(
                "SELECT grp, COUNT(*) AS n, SUM(price_s2) AS s2, MIN(tax_s4) AS min4, MAX(price_s2) AS max2 \
                 FROM catalog \
                 WHERE price_s2 {neg}IN (SELECT tax_s4 FROM catalog WHERE grp = '{g}' AND tax_s4 IS NOT NULL) \
                 GROUP BY grp ORDER BY grp ASC"
            );
            (sql, true, false)
        }
        // 2: JSON operators (`->`, `->>`, dot-path `jdoc.tag`, `JSON_EXTRACT`, typed extractors, `u64 > i64::MAX`)
        2 => {
            let tag = ["pro", "air", "max", "lite"][rng.random_range(0..4)];
            let sql = format!(
                "SELECT id, jdoc.tag AS dot_tag, jdoc->>'uid' AS uid_txt, \
                 JSON_INT(jdoc, 'uid') AS uid_i64, \
                 JSON_INT(jdoc, 'hw.ram') AS ram, \
                 JSON_BOOL(jdoc, 'hw.oled') AS oled, \
                 jdoc->'arr' AS arr_json \
                 FROM catalog \
                 WHERE jdoc->>'tag' = '{tag}' OR JSON_INT(jdoc, 'hw.ram') >= 32 \
                 ORDER BY id ASC"
            );
            (sql, true, false)
        }
        // 3: JSON `-0.0` vs `0.0` float extraction + mixed-type path `flex` + `CAST` / `::`
        3 => {
            let sql = "SELECT id, \
                 jdoc->>'delta' AS delta_txt, \
                 JSON_FLOAT(jdoc, 'delta') AS delta_f64, \
                 jdoc->'flex' AS flex_raw, \
                 jdoc->>'flex' AS flex_txt, \
                 JSON_INT(jdoc, 'flex') AS flex_int, \
                 CAST(JSON_INT(jdoc, 'hw.ram') AS TEXT) AS ram_cast \
                 FROM catalog \
                 WHERE JSON_FLOAT(jdoc, 'delta') = 0.0 OR JSON_INT(jdoc, 'flex') = 7 \
                 ORDER BY id ASC"
                .to_owned();
            (sql, true, false)
        }
        // 4: JSON `GROUP BY` expression + aggregates
        4 => {
            let sql = "SELECT jdoc->>'tag' AS tag, JSON_BOOL(jdoc, 'hw.oled') AS oled, \
                 COUNT(*) AS cnt, SUM(JSON_INT(jdoc, 'hw.ram')) AS total_ram \
                 FROM catalog \
                 WHERE jdoc IS NOT NULL \
                 GROUP BY jdoc->>'tag', JSON_BOOL(jdoc, 'hw.oled') \
                 ORDER BY tag ASC, oled ASC"
                .to_owned();
            (sql, true, false)
        }
        // 5: JOIN between `catalog` (with Decimal/JSON & dropped/added columns) and `orders`
        5 => {
            let extra = if state.evolved {
                ", cat.fee_s3, o.shipping_cents"
            } else {
                ""
            };
            let sql = format!(
                "SELECT o.id AS oid, cat.id AS cid, cat.jdoc->>'tag' AS tag, cat.price_s2{extra} \
                 FROM orders o INNER JOIN catalog cat ON o.cust_id = cat.id \
                 WHERE JSON_BOOL(cat.jdoc, 'hw.oled') = true \
                 ORDER BY o.id ASC, cat.id ASC LIMIT 12"
            );
            (sql, true, false)
        }
        // 6: FTS top-K ranking pushdown (`WHERE fts_match(...) ORDER BY bm25() DESC, id ASC LIMIT k`)
        6 => {
            let kw = if rng.random_range(0..6) == 0 {
                "unfindabletokenxyz"
            } else {
                FTS_WORDS[rng.random_range(0..FTS_WORDS.len())]
            };
            let lim = if rng.random_range(0..5) == 0 {
                0
            } else {
                rng.random_range(1..10)
            };
            let sql = format!(
                "SELECT id, title, bm25() AS score FROM catalog \
                 WHERE fts_match('{kw}') \
                 ORDER BY bm25() DESC, id ASC LIMIT {lim}"
            );
            (sql, true, true)
        }
        // 7: `MATCH (title, jdoc) AGAINST (...)` with residual `Decimal` / `JSON` filter
        7 => {
            let kw = FTS_WORDS[rng.random_range(0..FTS_WORDS.len())];
            let sql = format!(
                "SELECT id, title, jdoc->>'tag' AS tag, bm25() AS score \
                 FROM catalog \
                 WHERE MATCH (title, jdoc) AGAINST ('{kw}') AND COALESCE(JSON_INT(jdoc, 'hw.ram'), 0) >= 16 \
                 ORDER BY id ASC"
            );
            (sql, true, true)
        }
        // 8: `NOT fts_match(...)` and grouped FTS aggregation
        _ => {
            let kw = FTS_WORDS[rng.random_range(0..FTS_WORDS.len())];
            if rng.random_bool(0.5) {
                let sql = format!(
                    "SELECT id, grp FROM catalog WHERE NOT fts_match('{kw}') ORDER BY id ASC"
                );
                (sql, true, false)
            } else {
                let sql = format!(
                    "SELECT grp, COUNT(*) AS hits, MAX(price_s2) AS top_price \
                     FROM catalog WHERE fts_match('{kw}') GROUP BY grp ORDER BY grp ASC"
                );
                (sql, true, false)
            }
        }
    }
}

/// Runs one full multi-phase differential history for `seed`.
pub fn run_differential_seed(seed: u64, queries_per_phase: usize, sqlite: &mut SqliteOracle) {
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    sqlite.reset();
    let cluster = DifferentialCluster::new(seed);

    // Create portable tables on all 4 engines + typed-extension `catalog` on the 3 RizzDB engines.
    cluster.exec_all(
        "CREATE TABLE customers (id INT PRIMARY KEY, name TEXT NOT NULL, region TEXT, score INT, active BOOL NOT NULL, legacy_c TEXT)",
        Some(sqlite),
    );
    cluster.exec_all(
        "CREATE TABLE orders (id INT PRIMARY KEY, cust_id INT, status TEXT, qty INT, unit_cents INT NOT NULL, discount FLOAT, junk_o INT)",
        Some(sqlite),
    );
    cluster.exec_all(
        "CREATE TABLE catalog (id INT PRIMARY KEY, grp TEXT, title TEXT NOT NULL, price_s2 DECIMAL(10, 2), tax_s4 DECIMAL(14, 4), jdoc JSON, obsolete_cat INT)",
        None,
    );

    // Seed initial rows + mutations in memtables.
    let mut cust_rows = Vec::new();
    for id in 1..=14i64 {
        let name = NAMES[rng.random_range(0..NAMES.len())];
        let reg = if rng.random_range(0..5) == 0 {
            "NULL".to_owned()
        } else {
            format!("'{}'", REGIONS[rng.random_range(0..REGIONS.len())])
        };
        let score = if rng.random_range(0..5) == 0 {
            "NULL".to_owned()
        } else {
            rng.random_range(-20..100).to_string()
        };
        let act = if rng.random_bool(0.6) {
            "true"
        } else {
            "false"
        };
        cust_rows.push(format!(
            "({id}, '{name}_{id}', {reg}, {score}, {act}, 'old_{id}')"
        ));
    }
    cluster.exec_all(
        &format!("INSERT INTO customers VALUES {}", cust_rows.join(", ")),
        Some(sqlite),
    );

    let mut ord_rows = Vec::new();
    for id in 101..=128i64 {
        let cid = if rng.random_range(0..6) == 0 {
            "NULL".to_owned()
        } else {
            rng.random_range(1..=14).to_string()
        };
        let st = if rng.random_range(0..8) == 0 {
            "NULL".to_owned()
        } else {
            format!("'{}'", STATUSES[rng.random_range(0..STATUSES.len())])
        };
        let qty = if rng.random_range(0..6) == 0 {
            "NULL".to_owned()
        } else {
            rng.random_range(1..=10).to_string()
        };
        let cents = rng.random_range(10..=260);
        let disc = if rng.random_range(0..5) == 0 {
            "NULL".to_owned()
        } else {
            format!("{}.5", rng.random_range(0..15))
        };
        ord_rows.push(format!("({id}, {cid}, {st}, {qty}, {cents}, {disc}, {id})"));
    }
    cluster.exec_all(
        &format!("INSERT INTO orders VALUES {}", ord_rows.join(", ")),
        Some(sqlite),
    );

    let mut cat_rows = Vec::new();
    for id in 1..=18usize {
        let grp = if rng.random_range(0..6) == 0 {
            "NULL".to_owned()
        } else {
            format!("'{}'", ["hw", "acc", "sw"][rng.random_range(0..3)])
        };
        let w1 = FTS_WORDS[rng.random_range(0..FTS_WORDS.len())];
        let w2 = FTS_WORDS[rng.random_range(0..FTS_WORDS.len())];
        let p2 = random_decimal_s2(&mut rng);
        let t4 = random_decimal_s4(&mut rng);
        let jdoc = random_json_literal(&mut rng, id);
        cat_rows.push(format!(
            "({id}, {grp}, '{w1} {w2} item {id}', {p2}, {t4}, {jdoc}, {id})"
        ));
    }
    cluster.exec_all(
        &format!("INSERT INTO catalog VALUES {}", cat_rows.join(", ")),
        None,
    );

    // Pre-checkpoint UPDATE and DELETE in memtable.
    cluster.exec_all(
        "UPDATE orders SET unit_cents = unit_cents + 15 WHERE id <= 108",
        Some(sqlite),
    );
    cluster.exec_all("DELETE FROM orders WHERE id = 127", Some(sqlite));
    cluster.exec_all("DELETE FROM catalog WHERE id = 17", None);

    let mut state = SchemaState { evolved: false };
    for q_idx in 0..queries_per_phase {
        let (sql, ordered) = gen_portable_query(&mut rng, state);
        cluster.verify_query(
            seed,
            &format!("memtable-portable-{q_idx}"),
            &sql,
            ordered,
            false,
            Some(sqlite),
        );
        let (esql, eord, efuzzy) = gen_extension_query(&mut rng, state, false);
        cluster.verify_query(
            seed,
            &format!("memtable-ext-{q_idx}"),
            &esql,
            eord,
            efuzzy,
            None,
        );
    }

    // Stage 2: SQL CHECKPOINT + Secondary Indexes + ALTER TABLE ADD/DROP COLUMN + post-ALTER DML.
    cluster.exec_all("CHECKPOINT", None);
    cluster.exec_all(
        "CREATE INDEX idx_cust_active_name ON customers USING BITMAP (active, name)",
        None,
    );
    cluster.exec_all(
        "CREATE INDEX idx_cust_reg_score ON customers USING ORDERED (region ASC, score DESC)",
        None,
    );
    cluster.exec_all(
        "CREATE INDEX idx_ord_status_cents ON orders USING ORDERED (status ASC, unit_cents DESC)",
        None,
    );
    cluster.exec_all(
        "CREATE INDEX idx_ord_cents_bands ON orders USING BITMAP (unit_cents BANDS (50, 120, 200))",
        None,
    );
    cluster.exec_all(
        "CREATE INDEX idx_cat_price ON catalog USING ORDERED (price_s2 DESC)",
        None,
    );
    cluster.exec_all(
        "CREATE INDEX idx_cat_jdoc ON catalog USING BITMAP (jdoc)",
        None,
    );
    cluster.exec_all(
        "CREATE FULLTEXT INDEX idx_cat_fts ON catalog (title, jdoc)",
        None,
    );
    cluster.settle_lsm();

    // Schema evolution: DROP unindexed columns (shifting physical slots vs live schema!) and ADD
    // columns with and without defaults across joined tables.
    cluster.exec_all("ALTER TABLE customers DROP COLUMN legacy_c", Some(sqlite));
    cluster.exec_all(
        "ALTER TABLE customers ADD COLUMN bonus INT NOT NULL DEFAULT 15",
        Some(sqlite),
    );
    cluster.exec_all("ALTER TABLE customers ADD COLUMN note TEXT", Some(sqlite));

    cluster.exec_all("ALTER TABLE orders DROP COLUMN junk_o", Some(sqlite));
    cluster.exec_all(
        "ALTER TABLE orders ADD COLUMN shipping_cents INT NOT NULL DEFAULT 50",
        Some(sqlite),
    );
    cluster.exec_all(
        "ALTER TABLE orders ADD COLUMN tag TEXT DEFAULT 'std'",
        Some(sqlite),
    );

    cluster.exec_all("ALTER TABLE catalog DROP COLUMN obsolete_cat", None);
    cluster.exec_all(
        "ALTER TABLE catalog ADD COLUMN fee_s3 DECIMAL(12, 3) NOT NULL DEFAULT 1.250",
        None,
    );
    cluster.exec_all("ALTER TABLE catalog ADD COLUMN extra_json JSON", None);
    state.evolved = true;

    // Post-ALTER DML in memtable overlaid over pre-ALTER L0 runs.
    cluster.exec_all(
        "INSERT INTO customers VALUES (15, 'Zara_15', 'eu', 77, true, 40, 'vip'), (16, 'Yuki_16', NULL, NULL, false, 10, NULL)",
        Some(sqlite),
    );
    cluster.exec_all(
        "UPDATE customers SET score = score + 5, bonus = bonus + 5 WHERE id <= 5",
        Some(sqlite),
    );
    cluster.exec_all(
        "INSERT INTO orders VALUES (129, 15, 'paid', 4, 180, 2.5, 25, 'express'), (130, 2, 'shipped', NULL, 95, NULL, 60, NULL)",
        Some(sqlite),
    );
    cluster.exec_all("DELETE FROM orders WHERE id = 103", Some(sqlite));
    let post_j1 = random_json_literal(&mut rng, 19);
    let post_j2 = random_json_literal(&mut rng, 20);
    cluster.exec_all(
        &format!(
            "INSERT INTO catalog VALUES \
             (19, 'hw', 'quantum oled flagship', DECIMAL '199.95', DECIMAL '199.9500', {post_j1}, DECIMAL '3.500', JSON '{{\"post\":true}}'), \
             (20, 'sw', 'wireless studio suite', DECIMAL '49.50', DECIMAL '12.1250', {post_j2}, DECIMAL '0.750', NULL)"
        ),
        None,
    );
    cluster.exec_all(
        "UPDATE catalog SET title = 'camera ultrabook updated' WHERE id = 2",
        None,
    );

    for q_idx in 0..queries_per_phase {
        let (sql, ordered) = gen_portable_query(&mut rng, state);
        cluster.verify_query(
            seed,
            &format!("evolved-mixed-{q_idx}"),
            &sql,
            ordered,
            false,
            Some(sqlite),
        );
        let (esql, eord, efuzzy) = gen_extension_query(&mut rng, state, true);
        cluster.verify_query(
            seed,
            &format!("evolved-ext-{q_idx}"),
            &esql,
            eord,
            efuzzy,
            None,
        );
    }

    // Stage 3: SQL COMPACT TABLE (deep row groups + JsonShredded + dropped-slot removal) +
    // CHECKPOINT (.fts / .jbm persistence) + fresh memtable delta writes.
    cluster.exec_all("COMPACT TABLE customers", None);
    cluster.exec_all("COMPACT TABLE orders", None);
    cluster.exec_all("COMPACT TABLE catalog", None);
    cluster.exec_all("CHECKPOINT", None);
    cluster.settle_lsm();

    cluster.exec_all(
        "INSERT INTO orders VALUES (131, 1, 'paid', 3, 210, 0.0, 35, 'delta')",
        Some(sqlite),
    );
    let post_j3 = random_json_literal(&mut rng, 21);
    cluster.exec_all(
        &format!(
            "INSERT INTO catalog VALUES (21, 'acc', 'mechanical nvme dock', DECIMAL '88.00', DECIMAL '88.0000', {post_j3}, DECIMAL '2.125', NULL)"
        ),
        None,
    );
    cluster.exec_all("DELETE FROM catalog WHERE id = 5", None);

    for q_idx in 0..queries_per_phase {
        let (sql, ordered) = gen_portable_query(&mut rng, state);
        cluster.verify_query(
            seed,
            &format!("compacted-{q_idx}"),
            &sql,
            ordered,
            false,
            Some(sqlite),
        );
        let (esql, eord, efuzzy) = gen_extension_query(&mut rng, state, true);
        cluster.verify_query(
            seed,
            &format!("compacted-ext-{q_idx}"),
            &esql,
            eord,
            efuzzy,
            None,
        );
    }
}

/// Wide-table SQL differential past the 512-row `RANK_SLOTS` and 4,096-row column-chunk
/// boundaries, with interleaved `CHECKPOINT` flushes, post-checkpoint `UPDATE`s introducing new
/// dictionary values (`Dict::extra`), `DELETE`s, and `COMPACT TABLE`.
#[allow(dead_code)]
pub fn run_wide_table_differential_seed(seed: u64, sqlite: &mut SqliteOracle) {
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    sqlite.reset();
    let cluster = DifferentialCluster::new(seed);

    cluster.exec_all(
        "CREATE TABLE wide_items (id INT PRIMARY KEY, grp TEXT NOT NULL, tag TEXT, label TEXT, amount INT NOT NULL, note TEXT)",
        Some(sqlite),
    );

    // Insert 4,500 rows (>512 RANK_SLOTS multiples and >4,096 column-chunk boundary) in batches.
    const TOTAL_ROWS: usize = 4_500;
    const BATCH_ROWS: usize = 500;
    let groups = ["g0", "g1", "g2", "g3", "g4", "g5", "g6", "g7"];
    let tags = ["t0", "t1", "t2", "t3", "t4", "t5"];
    let prefixes = ["alpha", "beta", "gamma", "delta"];

    for batch_start in (1..=TOTAL_ROWS).step_by(BATCH_ROWS) {
        let batch_end = (batch_start + BATCH_ROWS - 1).min(TOTAL_ROWS);
        let mut vals = Vec::with_capacity(batch_end - batch_start + 1);
        for id in batch_start..=batch_end {
            let grp = groups[(id + rng.random_range(0..2usize)) % groups.len()];
            // Force a deterministic mix of NULL and non-NULL around 512-row multiples and
            // across the 4,096-row chunk split.
            let tag = if id % 7 == 0 || id == 512 || id == 1536 || id == 4096 {
                "NULL".to_owned()
            } else {
                format!(
                    "'{}'",
                    tags[(id + rng.random_range(0..tags.len())) % tags.len()]
                )
            };
            let label = if id % 13 == 0 || id == 1024 || id == 2048 {
                "NULL".to_owned()
            } else {
                let p = prefixes[id % prefixes.len()];
                format!("'{p}_{id:04}'")
            };
            let amount = rng.random_range(-500..2_000i64);
            let note = if id % 5 == 0 {
                "NULL".to_owned()
            } else {
                format!("'n{}'", id % 19)
            };
            vals.push(format!("({id}, '{grp}', {tag}, {label}, {amount}, {note})"));
        }
        cluster.exec_all(
            &format!("INSERT INTO wide_items VALUES {}", vals.join(", ")),
            Some(sqlite),
        );
    }

    // Flush to disk runs (creating DICT / DICT+FSST chunks with RANK_SLOTS across >4,096 rows).
    cluster.exec_all("CHECKPOINT", None);
    cluster.settle_lsm();

    // Interleaved post-checkpoint UPDATEs (introducing unseen TEXT values so Dict::extra is
    // populated alongside flushed dictionaries), DELETEs, and INSERTs.
    cluster.exec_all(
        "UPDATE wide_items SET grp = 'grp_extra_a', tag = 'tag_extra_a' WHERE id >= 500 AND id <= 540",
        Some(sqlite),
    );
    cluster.exec_all(
        "UPDATE wide_items SET grp = 'grp_extra_b', label = 'beta_updated' WHERE id IN (512, 1024, 1536, 2048, 4096, 4097)",
        Some(sqlite),
    );
    cluster.exec_all(
        "DELETE FROM wide_items WHERE id IN (511, 1023, 2047, 4095, 4499)",
        Some(sqlite),
    );
    cluster.exec_all(
        "INSERT INTO wide_items VALUES \
         (4501, 'grp_new_1', 'tag_new', 'alpha_4501', 777, 'fresh'), \
         (4502, 'grp_new_2', NULL, NULL, -12, NULL)",
        Some(sqlite),
    );

    // Flush a second L0 run, then overlay fresh memtable UPDATEs so scans merge disk + memtable.
    cluster.exec_all("CHECKPOINT", None);
    cluster.settle_lsm();
    cluster.exec_all(
        "UPDATE wide_items SET tag = 'mem_extra_tag', note = 'mem_note' WHERE id >= 4080 AND id <= 4120",
        Some(sqlite),
    );
    cluster.exec_all(
        "UPDATE wide_items SET label = 'gamma_mem_513' WHERE id = 513",
        Some(sqlite),
    );

    let run_checks = |phase: &str, rng: &mut ChaCha8Rng, sqlite: &mut SqliteOracle| {
        let targeted: &[(&str, bool)] = &[
            // 2-column TEXT GROUP BY across flushed Dict + post-update Dict::extra.
            (
                "SELECT grp, tag, COUNT(*) AS cnt, SUM(amount) AS total, MIN(amount) AS lo, MAX(amount) AS hi \
                 FROM wide_items GROUP BY grp, tag ORDER BY grp, tag",
                true,
            ),
            // Nullable TEXT LIKE crossing 512-row RANK_SLOTS and 4,096-row chunk boundaries.
            (
                "SELECT id, grp, label FROM wide_items WHERE label LIKE 'beta%' ORDER BY id LIMIT 40",
                true,
            ),
            (
                "SELECT COUNT(*) AS cnt, SUM(amount) AS total FROM wide_items WHERE label LIKE 'alpha%' AND tag IS NOT NULL",
                false,
            ),
            (
                "SELECT id, label, tag FROM wide_items WHERE label LIKE '%512%' OR label LIKE '%4096%' OR label LIKE '%updated%' ORDER BY id",
                true,
            ),
            // Multi-column GROUP BY with LIKE filter and HAVING.
            (
                "SELECT grp, note, COUNT(*) AS c FROM wide_items \
                 WHERE label LIKE 'gamma%' OR tag LIKE 'mem%' \
                 GROUP BY grp, note HAVING COUNT(*) >= 2 ORDER BY c DESC, grp ASC, note ASC",
                true,
            ),
            // Top-N across full wide table.
            (
                "SELECT id, grp, tag, amount FROM wide_items WHERE amount >= 1000 ORDER BY amount DESC, id ASC LIMIT 25",
                true,
            ),
        ];
        for (idx, &(sql, ordered)) in targeted.iter().enumerate() {
            cluster.verify_query(
                seed,
                &format!("{phase}-targeted-{idx}"),
                sql,
                ordered,
                false,
                Some(sqlite),
            );
        }

        // Seed-randomized queries over the wide table.
        let like_pats = ["alpha%", "beta%", "gamma%", "%_05%", "%_40%", "%extra%"];
        for q_idx in 0..4usize {
            let pat = like_pats[rng.random_range(0..like_pats.len())];
            let lo = rng.random_range(-400..500i64);
            let hi = lo + rng.random_range(400..1500i64);
            let sql = match q_idx % 2 {
                0 => format!(
                    "SELECT grp, tag, COUNT(*) AS n, SUM(amount) AS s \
                     FROM wide_items WHERE amount >= {lo} AND amount <= {hi} AND (label LIKE '{pat}' OR tag IS NULL) \
                     GROUP BY grp, tag ORDER BY grp, tag"
                ),
                _ => format!(
                    "SELECT id, grp, tag, label, amount FROM wide_items \
                     WHERE label LIKE '{pat}' AND amount >= {lo} ORDER BY id ASC LIMIT 30"
                ),
            };
            cluster.verify_query(
                seed,
                &format!("{phase}-rand-{q_idx}"),
                &sql,
                true,
                false,
                Some(sqlite),
            );
        }
    };

    run_checks("wide-mixed", &mut rng, sqlite);

    // Compact to deep row groups + fresh post-compact memtable update, then re-verify.
    cluster.exec_all("COMPACT TABLE wide_items", None);
    cluster.exec_all("CHECKPOINT", None);
    cluster.settle_lsm();
    cluster.exec_all(
        "UPDATE wide_items SET grp = 'post_compact_grp', label = 'beta_post_compact' WHERE id IN (512, 2048, 4096)",
        Some(sqlite),
    );
    run_checks("wide-compacted", &mut rng, sqlite);
}

const ADVERSARIAL_TOKENS: &[&str] = &[
    "SELECT",
    "FROM",
    "WHERE",
    "JOIN",
    "LEFT",
    "CROSS",
    "ON",
    "GROUP",
    "BY",
    "HAVING",
    "ORDER",
    "LIMIT",
    "OFFSET",
    "WITH",
    "AS",
    "CASE",
    "WHEN",
    "THEN",
    "ELSE",
    "END",
    "COALESCE",
    "NULLIF",
    "CAST",
    "IN",
    "NOT",
    "EXISTS",
    "AND",
    "OR",
    "IS",
    "NULL",
    "LIKE",
    "BETWEEN",
    "DISTINCT",
    "INSERT",
    "INTO",
    "VALUES",
    "UPDATE",
    "SET",
    "DELETE",
    "CREATE",
    "ALTER",
    "DROP",
    "TABLE",
    "COLUMN",
    "INDEX",
    "CHECKPOINT",
    "COMPACT",
    "TRUNCATE",
    "EXPLAIN",
    "ANALYZE",
    "LOGICAL",
    "COUNT",
    "SUM",
    "AVG",
    "MIN",
    "MAX",
    "JSON_INT",
    "JSON_FLOAT",
    "JSON_TEXT",
    "JSON_BOOL",
    "JSON_EXTRACT",
    "fts_match",
    "bm25",
    "MATCH",
    "AGAINST",
    "t",
    "c",
    "id",
    "v",
    "txt",
    "dec2",
    "dec4",
    "jdoc",
    "flag",
    "(",
    ")",
    ",",
    ";",
    "*",
    "+",
    "-",
    "/",
    "=",
    "<>",
    "<",
    ">=",
    "->",
    "->>",
    "::",
    "$1",
    "$0",
    "$999",
    "0",
    "-9223372036854775808",
    "99999999999999999999999999999",
    "1e999",
    "'str'",
    "'{\"a\":1}'",
    "'unterminated",
    "/* unclosed",
    "\"quoted\"",
    "INT",
    "TEXT",
    "JSON",
    "BOOL",
    "FLOAT",
    "DECIMAL(18, 6)",
    "DECIMAL(99, 99)",
    "DATE",
    "TIMESTAMP",
];

fn gen_adversarial_sql(rng: &mut ChaCha8Rng, idx: usize) -> String {
    match idx % 22 {
        0 => "SELECT NULLIF(1, 'text') FROM t".to_owned(),
        1 => "SELECT COALESCE('abc', 123, true) FROM t".to_owned(),
        2 => "SELECT CASE WHEN id > 1 THEN 'str' ELSE 42 END FROM t".to_owned(),
        3 => "SELECT CASE id WHEN 'wrong_type' THEN 1 ELSE 2 END FROM t".to_owned(),
        4 => "SELECT * FROM t WHERE id = 'not_an_int'".to_owned(),
        5 => "SELECT * FROM t WHERE id IN (1, 'two', true)".to_owned(),
        6 => "SELECT * FROM t WHERE id IN (SELECT txt FROM t)".to_owned(),
        7 => "SELECT * FROM t WHERE dec2 IN (SELECT txt FROM t)".to_owned(),
        8 => "SELECT id / 0 FROM t".to_owned(),
        9 => "SELECT (-9223372036854775808) / -1, -(-9223372036854775808) FROM t".to_owned(),
        10 => "SELECT SUM(COUNT(*)) FROM t".to_owned(),
        11 => "SELECT CAST('not_json' AS JSON), CAST('not_int' AS INT) FROM t".to_owned(),
        12 => "CREATE TABLE bad_dec (id INT PRIMARY KEY, d DECIMAL(30, 5))".to_owned(),
        13 => "CREATE TABLE bad_dec2 (id INT PRIMARY KEY, d DECIMAL(4, 9))".to_owned(),
        14 => "ALTER TABLE t DROP COLUMN id".to_owned(),
        15 => "UPDATE t SET id = id + 1 WHERE id = 1".to_owned(),
        16 => {
            "SELECT a.id, bm25() FROM t a INNER JOIN t b ON a.id = b.id WHERE fts_match('quantum')"
                .to_owned()
        }
        17 => "SELECT * FROM t WHERE fts_match('missing_idx', 'quantum')".to_owned(),
        // Exceed MAX_EXPR_DEPTH (64): 96 nested parentheses / NOTs / CASEs
        18 => {
            let depth = 96;
            let open = "(".repeat(depth);
            let close = ")".repeat(depth);
            format!("SELECT {open}id + 1{close} FROM t")
        }
        // Exceed MAX_ARITH_CHAIN (256): 300 chained additions
        19 => {
            let chain = std::iter::repeat_n("1", 305)
                .collect::<Vec<_>>()
                .join(" + ");
            format!("SELECT {chain} FROM t")
        }
        // Wide associative AND/OR/IN chain (600 terms) — must balance without stack overflow
        20 => {
            let terms = (0..600)
                .map(|k| format!("id <> {}", k + 1000))
                .collect::<Vec<_>>()
                .join(" AND ");
            format!("SELECT COUNT(*) FROM t WHERE {terms}")
        }
        // Random token-spliced / byte-corrupted SQL fuzz input
        _ => {
            let len = rng.random_range(1..=28);
            let mut parts = Vec::with_capacity(len);
            for _ in 0..len {
                if rng.random_range(0..12) == 0 {
                    // Inject arbitrary punctuation / non-ASCII / NUL characters
                    let junk =
                        ["\0", "🚀", "$$", "@@", "/*", "*/", "''", "\"\""][rng.random_range(0..8)];
                    parts.push(junk);
                } else {
                    parts.push(ADVERSARIAL_TOKENS[rng.random_range(0..ADVERSARIAL_TOKENS.len())]);
                }
            }
            parts.join(" ")
        }
    }
}

/// Verifies the strict **"never panics, never escapes memory or time budget"** invariant on both
/// `RowStorage::Lsm` and `RowStorage::Column`.
#[allow(clippy::disallowed_methods)]
pub fn run_adversarial_never_panics_seed(seed: u64, cases: usize) {
    let mut rng = ChaCha8Rng::seed_from_u64(seed ^ 0xA1D5_BEEF);
    for storage in [RowStorage::Lsm, RowStorage::Column] {
        let engine = Engine::create(
            Arc::new(SimVfs::new(seed ^ (storage as u64 + 0x77))),
            EngineConfig {
                row_storage: storage,
                maintenance: Maintenance::Background { workers: 1 },
                ..Default::default()
            },
        )
        .unwrap();

        execute_sql(
            &engine,
            "CREATE TABLE t (id INT PRIMARY KEY, v INT, txt TEXT NOT NULL, dec2 DECIMAL(10, 2), dec4 DECIMAL(14, 4), jdoc JSON, flag BOOL NOT NULL)",
        )
        .unwrap();
        let mut rows = Vec::new();
        for id in 1..=24i64 {
            rows.push(format!(
                "({id}, {}, 'quantum oled row {id}', DECIMAL '{id}.25', DECIMAL '{id}.2500', JSON '{{\"k\":{id},\"big\":18446744073709551615,\"z\":-0.0}}', {})",
                id % 5,
                if id % 2 == 0 { "true" } else { "false" }
            ));
        }
        execute_sql(
            &engine,
            &format!("INSERT INTO t VALUES {}", rows.join(", ")),
        )
        .unwrap();
        execute_sql(&engine, "CREATE FULLTEXT INDEX idx_t_fts ON t (txt, jdoc)").unwrap();
        execute_sql(&engine, "CREATE INDEX idx_t_jdoc ON t USING BITMAP (jdoc)").unwrap();
        execute_sql(&engine, "CHECKPOINT").unwrap();
        assert!(engine.settle(Duration::from_secs(10)).unwrap());

        let pool = QueryMemoryPool::new(192 * 1024);

        // 1. Adversarial ill-typed, deep, and mutated SQL inputs: 0 panics, 0 leaked pool bytes,
        //    bounded execution time, also inside an active read-write transaction.
        for idx in 0..cases {
            let sql = gen_adversarial_sql(&mut rng, idx);
            let started = Instant::now();
            let outcome = catch_unwind(AssertUnwindSafe(|| {
                let deadline = Some(Instant::now() + Duration::from_millis(250));
                with_query_control(deadline, None, || {
                    pool.run(|| {
                        if let Ok(prep) = prepare_sql(&sql) {
                            let ro = engine.begin_read_only();
                            let _ = prep.describe(&ro);
                            let _ = prep.query(&ro, &[]);
                        }
                        // Run against a read-only snapshot or discarded transaction so random
                        // generated `DROP TABLE t` / `TRUNCATE t` mutations cannot destroy the
                        // fixture table for subsequent cases, while still exercising full binder +
                        // DML/tx execution paths.
                        let mut tx = engine.begin();
                        let _ = execute_sql_in_txn(&mut tx, &sql);
                        Ok::<(), Error>(())
                    })
                })
            }));
            assert!(
                outcome.is_ok(),
                "seed={seed} {storage:?} case={idx} PANICKED on adversarial SQL:\n{sql}"
            );
            assert_eq!(
                pool.used(),
                0,
                "seed={seed} {storage:?} case={idx} leaked QueryMemoryPool bytes on:\n{sql}"
            );
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "seed={seed} {storage:?} case={idx} exceeded time bound ({:?}) on:\n{sql}",
                started.elapsed()
            );
        }

        // Also test top-level `execute_sql` on non-destructive adversarial DDL/maintenance errors.
        for bad_ddl in [
            "CREATE TABLE bad1 (id INT PRIMARY KEY, d DECIMAL(39, 2))",
            "CREATE TABLE bad2 (id INT PRIMARY KEY, d DECIMAL(3, 6))",
            "ALTER TABLE t DROP COLUMN id",
            "ALTER TABLE t DROP COLUMN txt", // indexed by idx_t_fts -> ColumnInUse
            "COMPACT TABLE does_not_exist",
            "CHECKPOINT trailing_junk",
        ] {
            let res = catch_unwind(AssertUnwindSafe(|| execute_sql(&engine, bad_ddl)));
            assert!(res.is_ok(), "PANICKED on {bad_ddl}");
            assert!(res.unwrap().is_err(), "expected Err on {bad_ddl}");
        }

        // 2. Memory-budget bomb: materialized multi-way CROSS JOIN must be stopped cleanly by
        //    QueryMemoryPool (`MemoryBudgetExceeded`) without panicking or leaking pool bytes.
        let mem_bomb = "SELECT a.txt, b.txt, c.jdoc, d.jdoc \
                        FROM t a CROSS JOIN t b CROSS JOIN t c CROSS JOIN t d \
                        ORDER BY a.txt DESC";
        let mem_err = catch_unwind(AssertUnwindSafe(|| {
            pool.run(|| execute_sql(&engine, mem_bomb))
        }))
        .expect("memory bomb must not panic")
        .expect_err("memory bomb must fail under 192 KiB QueryMemoryPool");
        assert!(
            matches!(mem_err, Error::MemoryBudgetExceeded { .. }),
            "seed={seed} {storage:?}: expected MemoryBudgetExceeded, got {mem_err:?}"
        );
        assert_eq!(pool.used(), 0);

        // 3. Time-budget bomb: 5-way CROSS JOIN aggregate must stop promptly with QueryCancelled
        //    under a 15 ms cooperative deadline.
        let time_bomb = "SELECT COUNT(*) \
                         FROM t a CROSS JOIN t b CROSS JOIN t c CROSS JOIN t d CROSS JOIN t e";
        let t0 = Instant::now();
        let time_err = catch_unwind(AssertUnwindSafe(|| {
            let deadline = Some(Instant::now() + Duration::from_millis(15));
            with_query_control(deadline, None, || execute_sql(&engine, time_bomb))
        }))
        .expect("time bomb must not panic")
        .expect_err("time bomb must fail under 15 ms deadline");
        assert!(
            matches!(time_err, Error::QueryCancelled { .. }),
            "seed={seed} {storage:?}: expected QueryCancelled, got {time_err:?}"
        );
        assert!(t0.elapsed() < Duration::from_secs(2));
        assert_eq!(pool.used(), 0);
    }
}
