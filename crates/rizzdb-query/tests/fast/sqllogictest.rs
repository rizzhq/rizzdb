//! Zero-dependency `sqllogictest`-style SQL verification corpus across all
//! three storage authorities (`Reference`, `Lsm`, `Column`), randomized SQL differential testing
//! against `rizzdb-model`, and cross-engine SQL differential verification against SQLite 3.

use std::ops::Not;
use std::process::Command;
use std::sync::Arc;

use rizzdb_core::Value;
use rizzdb_log::SimVfs;
use rizzdb_query::{
    Expr, Order, Query, SqlResult, col, count_star, execute_sql, execute_sql_query, lit, max, min,
    sum,
};
use rizzdb_txn::{Engine, EngineConfig, RowStorage};

const CORPUS: &[(&str, &str)] = &[
    (
        "01_crud_and_ddl.slt",
        include_str!("../slt/01_crud_and_ddl.slt"),
    ),
    (
        "02_predicates_and_3vl.slt",
        include_str!("../slt/02_predicates_and_3vl.slt"),
    ),
    (
        "03_joins_aggregates_and_having.slt",
        include_str!("../slt/03_joins_aggregates_and_having.slt"),
    ),
    (
        "04_expressions_ctes_and_subqueries.slt",
        include_str!("../slt/04_expressions_ctes_and_subqueries.slt"),
    ),
];

fn format_cell(v: &Value) -> String {
    match v {
        Value::Null => "NULL".to_owned(),
        Value::Bool(b) => b.to_string(),
        Value::Int64(n) => n.to_string(),
        Value::Float64(f) => format!("{}", f.get()),
        Value::Text(s) => s.to_string(),
        other => other.pg_text().unwrap_or_else(|| format!("{other:?}")),
    }
}

fn run_slt(name: &str, content: &str, storage: RowStorage, seed: u64) {
    let vfs = Arc::new(SimVfs::new(seed));
    let cfg = EngineConfig {
        row_storage: storage,
        ..Default::default()
    };
    let engine = Engine::create(vfs, cfg).expect("create engine");

    let lines: Vec<&str> = content.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i].trim();
        if line.is_empty() || line.starts_with('#') {
            i += 1;
            continue;
        }
        let header_line = i + 1;
        if line == "statement ok" || line == "statement error" {
            let expect_ok = line == "statement ok";
            i += 1;
            let mut sql_lines = Vec::new();
            while i < lines.len() && !lines[i].trim().is_empty() {
                sql_lines.push(lines[i]);
                i += 1;
            }
            let sql = sql_lines.join("\n");
            let res = execute_sql(&engine, &sql);
            if expect_ok {
                res.unwrap_or_else(|e| {
                    panic!(
                        "[{storage:?}] {name}:{header_line}: expected ok, got error: {e}\nSQL:\n{sql}"
                    )
                });
                if sql.to_ascii_uppercase().contains("CREATE")
                    && sql.to_ascii_uppercase().contains("INDEX")
                {
                    assert!(
                        engine
                            .settle(std::time::Duration::from_secs(30))
                            .expect("settle index build")
                    );
                }
            } else {
                assert!(
                    res.is_err(),
                    "[{storage:?}] {name}:{header_line}: expected error, got {res:?}\nSQL:\n{sql}"
                );
            }
        } else if let Some(rest) = line.strip_prefix("query ") {
            let parts: Vec<&str> = rest.split_whitespace().collect();
            let sort_rows = parts.get(1).copied() == Some("rowsort");
            i += 1;
            let mut sql_lines = Vec::new();
            while i < lines.len() && lines[i].trim() != "----" {
                sql_lines.push(lines[i]);
                i += 1;
            }
            assert!(
                i < lines.len() && lines[i].trim() == "----",
                "{name}:{header_line}: missing ---- separator"
            );
            i += 1; // skip ----
            let mut expected: Vec<String> = Vec::new();
            while i < lines.len() && !lines[i].trim().is_empty() {
                expected.push(lines[i].to_owned());
                i += 1;
            }
            let sql = sql_lines.join("\n");
            let rs = match execute_sql(&engine, &sql) {
                Ok(SqlResult::Query(rs)) => rs,
                other => panic!(
                    "[{storage:?}] {name}:{header_line}: expected Query result, got {other:?}\nSQL:\n{sql}"
                ),
            };
            let mut actual: Vec<String> = rs
                .to_rows()
                .into_iter()
                .map(|row| row.iter().map(format_cell).collect::<Vec<_>>().join("\t"))
                .collect();
            if sort_rows {
                actual.sort();
                expected.sort();
            }
            assert_eq!(
                actual, expected,
                "[{storage:?}] {name}:{header_line}: query result mismatch\nSQL:\n{sql}"
            );
        } else {
            panic!("{name}:{header_line}: unknown sqllogictest directive: {line:?}");
        }
    }
}

#[test]
fn sqllogictest_corpus_passes_on_every_storage() {
    for (si, storage) in [RowStorage::Reference, RowStorage::Lsm, RowStorage::Column]
        .into_iter()
        .enumerate()
    {
        for (ci, (name, body)) in CORPUS.iter().enumerate() {
            run_slt(name, body, storage, 4800 + (si as u64) * 100 + ci as u64);
        }
    }
}

struct XorShift64(u64);

impl XorShift64 {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn gen_range(&mut self, upper: usize) -> usize {
        (self.next_u64() as usize) % upper
    }
}

fn gen_atom(rng: &mut XorShift64) -> (String, Expr) {
    match rng.gen_range(6) {
        0 => {
            let v = (rng.gen_range(9) as i64) - 2;
            match rng.gen_range(4) {
                0 => (format!("v = {v}"), col("v").eq(lit(v))),
                1 => (format!("v < {v}"), col("v").lt(lit(v))),
                2 => (format!("v >= {v}"), col("v").ge(lit(v))),
                _ => (format!("v <> {v}"), col("v").ne(lit(v))),
            }
        }
        1 => {
            let lo = (rng.gen_range(5) as i64) - 1;
            let hi = lo + (rng.gen_range(5) as i64);
            (
                format!("v BETWEEN {lo} AND {hi}"),
                col("v").ge(lit(lo)).and(col("v").le(lit(hi))),
            )
        }
        2 => {
            let a = (rng.gen_range(6) as i64) - 1;
            let b = (rng.gen_range(6) as i64) - 1;
            let negated = rng.gen_range(2) == 1;
            let base = col("v").eq(lit(a)).or(col("v").eq(lit(b)));
            if negated {
                (format!("v NOT IN ({a}, {b})"), base.not())
            } else {
                (format!("v IN ({a}, {b})"), base)
            }
        }
        3 => {
            let c = if rng.gen_range(2) == 0 { "grp" } else { "v" };
            if rng.gen_range(2) == 0 {
                (format!("{c} IS NULL"), col(c).is_null())
            } else {
                (format!("{c} IS NOT NULL"), col(c).is_null().not())
            }
        }
        4 => {
            let g = ["'a'", "'b'", "'c'"][rng.gen_range(3)];
            let gv = &g[1..2];
            if rng.gen_range(2) == 0 {
                (format!("grp = {g}"), col("grp").eq(lit(gv)))
            } else {
                (format!("grp <> {g}"), col("grp").ne(lit(gv)))
            }
        }
        _ => {
            let v = (rng.gen_range(6) as i64) - 1;
            (
                format!("v IN ({v}, NULL)"),
                col("v").eq(lit(v)).or(col("v").eq(lit(Value::Null))),
            )
        }
    }
}

fn gen_predicate(rng: &mut XorShift64, depth: usize) -> (String, Expr) {
    if depth == 0 || rng.gen_range(3) == 0 {
        return gen_atom(rng);
    }
    match rng.gen_range(3) {
        0 => {
            let (ls, le) = gen_predicate(rng, depth - 1);
            let (rs, re) = gen_predicate(rng, depth - 1);
            (format!("({ls} AND {rs})"), le.and(re))
        }
        1 => {
            let (ls, le) = gen_predicate(rng, depth - 1);
            let (rs, re) = gen_predicate(rng, depth - 1);
            (format!("({ls} OR {rs})"), le.or(re))
        }
        _ => {
            let (s, e) = gen_predicate(rng, depth - 1);
            (format!("(NOT {s})"), e.not())
        }
    }
}

#[test]
fn randomized_sql_matches_reference_model() {
    let seed = std::env::var("RIZZDB_SEED")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0x48_52_49_5A_5A);
    let mut rng = XorShift64(seed);

    for storage in [RowStorage::Reference, RowStorage::Lsm, RowStorage::Column] {
        let vfs = Arc::new(SimVfs::new(seed ^ (storage as u64 + 1)));
        let cfg = EngineConfig {
            row_storage: storage,
            ..Default::default()
        };
        let engine = Engine::create(vfs, cfg).unwrap();

        execute_sql(
            &engine,
            "CREATE TABLE t (id INT PRIMARY KEY, grp TEXT, v INT)",
        )
        .unwrap();
        let mut vals = Vec::new();
        for id in 1..=30i64 {
            let grp = match rng.gen_range(4) {
                0 => "'a'",
                1 => "'b'",
                2 => "'c'",
                _ => "NULL",
            };
            let v = if rng.gen_range(5) == 0 {
                "NULL".to_owned()
            } else {
                ((rng.gen_range(9) as i64) - 2).to_string()
            };
            vals.push(format!("({id}, {grp}, {v})"));
        }
        execute_sql(
            &engine,
            &format!("INSERT INTO t VALUES {}", vals.join(", ")),
        )
        .unwrap();

        let ro = engine.begin_read_only();
        let tid = ro.table("t").unwrap();
        let def = ro.table_def(tid).unwrap();
        let snap = ro.scan(tid).unwrap();

        for q_idx in 0..40 {
            let (pred_sql, pred_expr) = gen_predicate(&mut rng, 2);
            let is_agg = rng.gen_range(2) == 0;
            let lim = if rng.gen_range(3) == 0 {
                Some(rng.gen_range(6) + 1)
            } else {
                None
            };
            let (sql, prog) = if is_agg {
                let lim_sql = lim.map_or_else(String::new, |n| format!(" LIMIT {n}"));
                let sql = format!(
                    "SELECT grp, COUNT(*), SUM(v), MIN(v), MAX(v) FROM t WHERE {pred_sql} GROUP BY grp ORDER BY grp ASC{lim_sql}"
                );
                let mut q = Query::table("t")
                    .filter(pred_expr)
                    .group_by(["grp"])
                    .agg(count_star())
                    .agg(sum("v"))
                    .agg(min("v"))
                    .agg(max("v"))
                    .order_by("grp", Order::AscNullsLast);
                if let Some(n) = lim {
                    q = q.limit(n);
                }
                (sql, q)
            } else {
                let desc = rng.gen_range(2) == 0;
                let dir_sql = if desc { "DESC" } else { "ASC" };
                let dir = Order::sql_default(desc);
                let lim_sql = lim.map_or_else(String::new, |n| format!(" LIMIT {n}"));
                let sql = format!(
                    "SELECT id, grp, v FROM t WHERE {pred_sql} ORDER BY id {dir_sql}{lim_sql}"
                );
                let mut q = Query::table("t")
                    .filter(pred_expr)
                    .select(["id", "grp", "v"])
                    .order_by("id", dir);
                if let Some(n) = lim {
                    q = q.limit(n);
                }
                (sql, q)
            };
            let actual = execute_sql_query(&ro, &sql).unwrap_or_else(|e| {
                panic!("seed={seed} {storage:?} q={q_idx} SQL failed: {sql}\n{e}")
            });
            let expected =
                rizzdb_model::query::evaluate(&prog.bind(&def).unwrap(), snap.clone()).unwrap();
            rizzdb_model::query::matches(&expected, &actual).unwrap_or_else(|e| {
                panic!("seed={seed} {storage:?} q={q_idx} mismatch on:\n{sql}\nerror: {e}")
            });
        }
    }
}

#[test]
fn sql_differential_against_sqlite() {
    let setup: &[&str] = &[
        "CREATE TABLE customers (id INT PRIMARY KEY, name TEXT NOT NULL, tier TEXT)",
        "CREATE TABLE orders (id INT PRIMARY KEY, cust_id INT, status TEXT, qty INT, price INT)",
        "INSERT INTO customers VALUES (1, 'Alice', 'gold'), (2, 'Bob', 'silver'), (3, 'Carol', NULL), (4, 'Dave', 'gold')",
        "INSERT INTO orders VALUES (10, 1, 'paid', 2, 50), (11, 1, 'paid', 3, 20), (12, 2, 'paid', 1, 200), (13, 2, 'cancelled', 5, 10), (14, 3, 'paid', NULL, 40), (15, NULL, 'paid', 4, 15)",
        "UPDATE orders SET price = (price + 10) * 2 / 2 WHERE id = 10",
        "CREATE INDEX idx_orders_price ON orders (price)",
        "CREATE INDEX idx_orders_qty_desc ON orders (qty DESC)",
        "CREATE INDEX idx_orders_status_price ON orders (status, price DESC)",
    ];

    let queries: &[&str] = &[
        "SELECT 1 + 2 * 3, -(5 - 2), UPPER('hello'), LOWER('WORLD'), TRIM('  hi  '), LENGTH('abcde'), SUBSTR('rizzdb', 2, 3)",
        "SELECT id, name FROM customers ORDER BY id ASC",
        "SELECT id, name FROM customers ORDER BY id DESC LIMIT 2 OFFSET 1",
        "SELECT DISTINCT tier FROM customers ORDER BY tier ASC",
        "SELECT id FROM orders WHERE qty IN (1, 3, NULL) ORDER BY id ASC",
        "SELECT id FROM orders WHERE qty NOT IN (1, 3, NULL) ORDER BY id ASC",
        "SELECT id FROM orders WHERE qty NOT IN (1, 3) ORDER BY id ASC",
        "SELECT id FROM orders WHERE price BETWEEN 20 AND 60 ORDER BY id ASC",
        "SELECT id FROM orders WHERE price NOT BETWEEN 20 AND 60 ORDER BY id ASC",
        "SELECT id FROM customers WHERE name LIKE 'A%' ORDER BY id ASC",
        "SELECT id FROM customers WHERE name LIKE '_o_' ORDER BY id ASC",
        "SELECT id FROM customers WHERE name NOT LIKE '%a%' ORDER BY id ASC",
        "SELECT c.name, o.price FROM customers c INNER JOIN orders o ON c.id = o.cust_id WHERE o.status = 'paid' ORDER BY c.name ASC, o.price ASC",
        "SELECT c.name, o.price FROM customers c LEFT JOIN orders o ON c.id = o.cust_id AND o.status = 'paid' ORDER BY c.name ASC, o.price ASC",
        "SELECT status, COUNT(*), SUM(price), MIN(price), MAX(price) FROM orders GROUP BY status ORDER BY status ASC",
        "SELECT cust_id, SUM(price) AS total FROM orders WHERE cust_id IS NOT NULL GROUP BY cust_id HAVING COUNT(*) >= 2 ORDER BY cust_id ASC",
        "SELECT cust_id FROM orders WHERE cust_id IS NOT NULL GROUP BY cust_id HAVING SUM(price) > 100 ORDER BY cust_id ASC",
        "SELECT COUNT(*) FROM orders HAVING COUNT(*) > 100",
        "SELECT COUNT(DISTINCT status), COUNT(DISTINCT qty), COUNT(DISTINCT cust_id), SUM(DISTINCT cust_id), COUNT(cust_id), SUM(cust_id), MIN(DISTINCT price) FROM orders",
        "SELECT status, COUNT(DISTINCT cust_id), SUM(DISTINCT cust_id), COUNT(*) FROM orders GROUP BY status ORDER BY status ASC",
        "SELECT cust_id, COUNT(DISTINCT status) AS n FROM orders WHERE cust_id IS NOT NULL GROUP BY cust_id ORDER BY cust_id ASC",
        "SELECT status FROM orders GROUP BY status HAVING COUNT(DISTINCT cust_id) >= 2 ORDER BY status ASC",
        "SELECT COUNT(DISTINCT tier) + 1 FROM customers",
        "SELECT COUNT(DISTINCT tier) FROM customers WHERE id > 100",
        "SELECT id, COALESCE(qty, 0) * price AS rev, CASE WHEN price >= 100 THEN 'hi' WHEN price >= 40 THEN 'mid' ELSE 'lo' END AS band FROM orders ORDER BY id ASC",
        "SELECT id, CASE tier WHEN 'gold' THEN 1 WHEN 'silver' THEN 2 ELSE 0 END AS rank FROM customers ORDER BY id ASC",
        "SELECT id, COALESCE(NULLIF(tier, 'gold'), 'other') AS t FROM customers ORDER BY id ASC",
        "SELECT id, ABS(price - 50) AS dist FROM orders ORDER BY dist ASC, id ASC",
        "WITH paid AS (SELECT cust_id, price FROM orders WHERE status = 'paid' AND cust_id IS NOT NULL), totals (cid, s) AS (SELECT cust_id, SUM(price) FROM paid GROUP BY cust_id) SELECT c.name, totals.s FROM customers c INNER JOIN totals ON c.id = totals.cid ORDER BY totals.s DESC",
        "SELECT sub.cust_id, sub.cnt FROM (SELECT cust_id, COUNT(*) AS cnt FROM orders WHERE cust_id IS NOT NULL GROUP BY cust_id) AS sub WHERE sub.cnt >= 2 ORDER BY sub.cust_id ASC",
        "SELECT name FROM customers WHERE id IN (SELECT cust_id FROM orders WHERE status = 'paid') ORDER BY name ASC",
        "SELECT name FROM customers WHERE id NOT IN (SELECT cust_id FROM orders WHERE status = 'paid')",
        "SELECT name FROM customers WHERE id NOT IN (SELECT cust_id FROM orders WHERE status = 'paid' AND cust_id IS NOT NULL) ORDER BY name ASC",
        "SELECT COUNT(*) FROM customers WHERE EXISTS (SELECT id FROM orders WHERE status = 'cancelled')",
        "SELECT COUNT(*) FROM customers WHERE NOT EXISTS (SELECT id FROM orders WHERE status = 'refunded')",
        "SELECT id FROM orders WHERE price = (SELECT MAX(price) FROM orders)",
        "SELECT (SELECT price FROM orders WHERE id = 9999)",
        // ORDER BY projected aggregate, unprojected aggregate, ordinals, and expressions.
        "SELECT status, COUNT(*), SUM(price) FROM orders GROUP BY status ORDER BY SUM(price) DESC, status ASC",
        "SELECT status, SUM(price) FROM orders GROUP BY status ORDER BY SUM(price) DESC LIMIT 2",
        "SELECT status FROM orders GROUP BY status ORDER BY SUM(price) DESC, status ASC",
        "SELECT status FROM orders GROUP BY status ORDER BY COUNT(*) DESC, SUM(price) DESC, status ASC LIMIT 2",
        "SELECT cust_id, SUM(price) FROM orders WHERE cust_id IS NOT NULL GROUP BY cust_id ORDER BY 2 DESC, 1 ASC",
        "SELECT id, price FROM orders ORDER BY 2 DESC, 1 ASC LIMIT 5",
        "SELECT status, COUNT(*) FROM orders GROUP BY status ORDER BY SUM(price) / COUNT(*) DESC, status ASC",
        "SELECT id, price FROM orders ORDER BY ABS(price - 50) ASC, id ASC LIMIT 5",
        // MIN/MAX from primary-key and ordered-index ends (ASC, DESC, nullable, prefix + range, empty).
        "SELECT MIN(id), MAX(id) FROM orders",
        "SELECT MIN(id), MAX(id) FROM orders WHERE id >= 11 AND id < 15",
        "SELECT MIN(id), MAX(id) FROM orders WHERE id > 100",
        "SELECT MIN(price), MAX(price), MIN(qty), MAX(qty) FROM orders",
        "SELECT MIN(price), MAX(price) FROM orders WHERE status = 'paid'",
        "SELECT MIN(price), MAX(price) FROM orders WHERE status = 'paid' AND price >= 20 AND price < 200",
        "SELECT MIN(price), MAX(price) FROM orders WHERE status = 'missing'",
        "SELECT MIN(id), MAX(price) FROM orders LIMIT 0",
        // Numeric coercion, %, ||, and ROUND differential checks against SQLite 3.
        "SELECT id FROM orders WHERE price > 25.5 ORDER BY id ASC",
        "SELECT id FROM orders WHERE qty > 1.5 ORDER BY id ASC",
        "SELECT id, id % 3 FROM orders ORDER BY id ASC",
        "SELECT id, ROUND(price / 7.0, 2) FROM orders WHERE price IS NOT NULL ORDER BY id ASC",
        "SELECT c.id, c.name || ':' || COALESCE(o.status, 'none') FROM customers c LEFT JOIN orders o ON c.id = o.cust_id ORDER BY c.id ASC, o.id ASC",
        "SELECT id, ROUND(price + 0.346, 2) FROM orders WHERE price IS NOT NULL ORDER BY id ASC",
    ];

    // Execute on SQLite 3 via Python stdlib sqlite3 (zero extra Rust dependencies).
    let py = r#"
import json, re, sqlite3, sys
def _pg_order_for_sqlite(q):
    out, i, n = [], 0, len(q)
    for m in re.finditer(r"\bORDER\s+BY\s+", q, re.I):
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
                elif re.match(r"(?i)(?:LIMIT|OFFSET|UNION|INTERSECT|EXCEPT)\b", q[j:]) and (j == m.end() or not q[j - 1].isalnum()):
                    break
            j += 1
        tail = q[start:j].strip()
        if tail:
            items.append(tail)
        rewritten = []
        for it in items:
            if re.search(r"\bNULLS\s+(FIRST|LAST)\s*$", it, re.I):
                rewritten.append(it)
            elif re.search(r"\bDESC\s*$", it, re.I):
                rewritten.append(it + " NULLS FIRST")
            elif re.search(r"\bASC\s*$", it, re.I):
                rewritten.append(it + " NULLS LAST")
            else:
                rewritten.append(it + " ASC NULLS LAST")
        out.append(", ".join(rewritten))
        if j < n and q[j].isalnum():
            out.append(" ")
        i = j
    out.append(q[i:])
    return "".join(out)
payload = json.loads(sys.stdin.read())
conn = sqlite3.connect(":memory:")
cur = conn.cursor()
cur.execute("PRAGMA case_sensitive_like = ON")
for stmt in payload["setup"]:
    cur.execute(stmt)
out = []
for q in payload["queries"]:
    cur.execute(_pg_order_for_sqlite(q))
    rows = []
    for r in cur.fetchall():
        rows.append(["NULL" if v is None else str(v) for v in r])
    out.append(rows)
print(json.dumps(out))
"#;
    let payload = format!(
        "{{\"setup\":[{}],\"queries\":[{}]}}",
        setup
            .iter()
            .map(|s| format!("{s:?}"))
            .collect::<Vec<_>>()
            .join(","),
        queries
            .iter()
            .map(|s| format!("{s:?}"))
            .collect::<Vec<_>>()
            .join(","),
    );
    let mut child = Command::new("python3")
        .arg("-c")
        .arg(py)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn python3 for sqlite3 differential");
    use std::io::Write;
    child
        .stdin
        .as_mut()
        .expect("stdin")
        .write_all(payload.as_bytes())
        .expect("write payload");
    let output = child.wait_with_output().expect("wait python3");
    assert!(
        output.status.success(),
        "sqlite3 oracle failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let sqlite_json = String::from_utf8(output.stdout).expect("utf8");

    // Execute the exact same setup & queries on RizzDB and compare JSON-serialized rows.
    let vfs = Arc::new(SimVfs::new(4899));
    let engine = Engine::create(vfs, EngineConfig::default()).unwrap();
    for stmt in setup {
        execute_sql(&engine, stmt).unwrap_or_else(|e| panic!("setup failed: {stmt}\n{e}"));
    }
    let ro = engine.begin_read_only();
    let idx_ids: Vec<_> = [
        "idx_orders_price",
        "idx_orders_qty_desc",
        "idx_orders_status_price",
    ]
    .into_iter()
    .filter_map(|n| ro.index(n))
    .collect();
    drop(ro);
    for idx_id in idx_ids {
        engine
            .wait_index_ready(idx_id, std::time::Duration::from_secs(10))
            .unwrap();
    }

    let mut rizz_results: Vec<Vec<Vec<String>>> = Vec::with_capacity(queries.len());
    for q in queries {
        let rs = match execute_sql(&engine, q) {
            Ok(SqlResult::Query(rs)) => rs,
            other => panic!("RizzDB query failed: {q}\ngot: {other:?}"),
        };
        let rows: Vec<Vec<String>> = rs
            .to_rows()
            .into_iter()
            .map(|r| r.iter().map(format_cell).collect())
            .collect();
        rizz_results.push(rows);
    }

    // Parse SQLite JSON output via a tiny comparison in Python or simple JSON comparison.
    let rizz_json = format!(
        "[{}]",
        rizz_results
            .iter()
            .map(|rows| {
                format!(
                    "[{}]",
                    rows.iter()
                        .map(|row| {
                            format!(
                                "[{}]",
                                row.iter()
                                    .map(|c| format!("{c:?}"))
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            )
                        })
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            })
            .collect::<Vec<_>>()
            .join(", ")
    );
    if rizz_json.trim() != sqlite_json.trim() {
        // Produce per-query diff for immediate diagnostics.
        let diff_py = r#"
import json, sys
data = json.loads(sys.stdin.read())
for i, (q, r, s) in enumerate(zip(data["queries"], data["rizz"], data["sqlite"])):
    if r != s:
        print(f"MISMATCH query #{i}: {q}\n  RizzDB: {r}\n  SQLite: {s}")
"#;
        let diff_payload = format!(
            "{{\"queries\":[{}],\"rizz\":{},\"sqlite\":{}}}",
            queries
                .iter()
                .map(|s| format!("{s:?}"))
                .collect::<Vec<_>>()
                .join(","),
            rizz_json,
            sqlite_json.trim(),
        );
        let mut c2 = Command::new("python3")
            .arg("-c")
            .arg(diff_py)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("spawn diff python3");
        c2.stdin
            .as_mut()
            .expect("stdin")
            .write_all(diff_payload.as_bytes())
            .expect("write diff payload");
        let out2 = c2.wait_with_output().expect("wait diff");
        panic!(
            "RizzDB vs SQLite differential mismatch:\n{}",
            String::from_utf8_lossy(&out2.stdout)
        );
    }
}
