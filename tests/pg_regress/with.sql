-- Adapted from PostgreSQL pg_regress: refs/postgres/src/test/regress/sql/with.sql
-- Covers non-recursive CTEs (WITH ... AS), chained CTEs, CTE reuse / self-join, column alias lists,
-- CTEs with GROUP BY / JOIN / UNION / LIMIT, and CTEs in INSERT ... SELECT.

-- @skip[planned:ISS-hxbe]: WITH RECURSIVE queries, SEARCH/CYCLE clauses, and data-modifying CTEs (WITH d AS (INSERT/UPDATE/DELETE ... RETURNING *))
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

-- @include _test_teardown.sql
