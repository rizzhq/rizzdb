-- Adapted from PostgreSQL pg_regress: refs/postgres/src/test/regress/sql/with.sql
-- Covers non-recursive CTEs (WITH ... AS), chained CTEs, CTE reuse / self-join, column alias lists,
-- CTEs with GROUP BY / JOIN / UNION / LIMIT, and CTEs in INSERT ... SELECT.

-- @skip[non-goal:pg-extended-cte]: SEARCH/CYCLE clauses and data-modifying CTEs (WITH d AS (INSERT/UPDATE/DELETE ... RETURNING *))
-- @skip[non-goal:explain-plan]: EXPLAIN (costs off) CTE MATERIALIZED / NOT MATERIALIZED plan checks

-- @include _test_setup.sql

-- Simple constant CTE
WITH q1(x, y) AS (SELECT 1, 2)
  SELECT * FROM q1, q1 AS q2;

-- Single CTE over table with filter and ORDER BY
WITH high_onek AS (
    SELECT unique1, four, stringu1 FROM onek WHERE unique1 >= 25
)
SELECT unique1, four, stringu1 FROM high_onek ORDER BY unique1;

-- Chained CTEs referencing earlier CTEs
WITH
  base AS (
      SELECT unique1, two, four, ten FROM onek WHERE unique1 < 20
  ),
  grouped AS (
      SELECT four, COUNT(*) AS cnt, SUM(unique1) AS total
      FROM base
      GROUP BY four
  )
SELECT four, cnt, total, total / cnt AS avg_int
  FROM grouped
  WHERE cnt >= 4
  ORDER BY four;

-- Reusing a CTE twice via self-join
WITH small AS (
    SELECT unique1, four FROM onek WHERE unique1 < 8
)
SELECT a.unique1 AS a_u1, b.unique1 AS b_u1, a.four
  FROM small a INNER JOIN small b ON a.four = b.four AND a.unique1 < b.unique1
  ORDER BY a_u1, b_u1;

-- CTE with explicit column alias list + UNION ALL
WITH combined(k, src) AS (
    SELECT f1, 'int2' FROM int2_tbl WHERE f1 >= 0
    UNION ALL
    SELECT f1, 'int4' FROM int4_tbl WHERE f1 > 0
)
SELECT k, src FROM combined ORDER BY k, src;

-- CTE feeding a LEFT JOIN with base table
WITH top_per_four AS (
    SELECT four, MAX(unique1) AS max_u1 FROM onek GROUP BY four
)
SELECT o.unique1, o.four, t.max_u1
  FROM onek o
  LEFT JOIN top_per_four t ON o.four = t.four AND o.unique1 = t.max_u1
  WHERE o.unique1 >= 26
  ORDER BY o.unique1;

-- MATERIALIZED / NOT MATERIALIZED hints
WITH m AS MATERIALIZED (SELECT unique1 FROM onek WHERE unique1 < 5),
     nm AS NOT MATERIALIZED (SELECT unique1 FROM onek WHERE unique1 >= 28)
SELECT unique1 FROM m UNION ALL SELECT unique1 FROM nm ORDER BY unique1;

-- WITH RECURSIVE: arithmetic series with VALUES anchor (UNION ALL)
WITH RECURSIVE t(n) AS (
    VALUES (1)
    UNION ALL
    SELECT n + 1 FROM t WHERE n < 10
)
SELECT SUM(n) AS total, COUNT(*) AS cnt FROM t;

-- WITH RECURSIVE: Fibonacci sequence
WITH RECURSIVE fib(n, a, b) AS (
    SELECT 1, 0, 1
    UNION ALL
    SELECT n + 1, b, a + b FROM fib WHERE n < 10
)
SELECT n, a FROM fib ORDER BY n;

-- WITH RECURSIVE: tree / hierarchy traversal joined against a base table
CREATE TABLE with_org (id BIGINT PRIMARY KEY, parent_id BIGINT, name TEXT NOT NULL);
INSERT INTO with_org VALUES
    (1, NULL, 'ceo'),
    (2, 1, 'vp_eng'),
    (3, 1, 'vp_sales'),
    (4, 2, 'eng_a'),
    (5, 2, 'eng_b'),
    (6, 4, 'intern');

WITH RECURSIVE tree(id, name, depth) AS (
    SELECT id, name, 0 FROM with_org WHERE parent_id IS NULL
    UNION ALL
    SELECT o.id, o.name, t.depth + 1
    FROM with_org o
    INNER JOIN tree t ON o.parent_id = t.id
)
SELECT id, name, depth FROM tree ORDER BY depth, id;

-- WITH RECURSIVE: cyclic graph reachability terminating via UNION deduplication
CREATE TABLE with_edge (src BIGINT NOT NULL, dst BIGINT NOT NULL);
INSERT INTO with_edge VALUES (1, 2), (2, 3), (3, 1), (3, 4), (4, 2);

WITH RECURSIVE reach(node) AS (
    SELECT CAST(1 AS BIGINT)
    UNION
    SELECT e.dst FROM with_edge e INNER JOIN reach r ON e.src = r.node
)
SELECT node FROM reach ORDER BY node;

-- WITH RECURSIVE referencing an earlier non-recursive CTE
WITH RECURSIVE
  roots AS (SELECT id, name FROM with_org WHERE parent_id = 1),
  sub(id, name, lvl) AS (
      SELECT id, name, 1 FROM roots
      UNION ALL
      SELECT o.id, o.name, s.lvl + 1 FROM with_org o INNER JOIN sub s ON o.parent_id = s.id
  )
SELECT id, name, lvl FROM sub ORDER BY lvl, id;

DROP TABLE with_edge;
DROP TABLE with_org;

-- @include _test_teardown.sql
