-- Adapted from PostgreSQL pg_regress: refs/postgres/src/test/regress/sql/subselect.sql
-- Covers scalar subqueries, IN / NOT IN subqueries (including NULL 3VL semantics),
-- uncorrelated EXISTS / NOT EXISTS, derived tables in FROM, and nested subqueries.

-- @skip[planned:ISS-xwph]: correlated scalar/EXISTS subqueries referencing outer columns and LATERAL subqueries
-- @skip[planned:ISS-bkqg]: ARRAY(SELECT ...) subqueries and ANY/ALL with arbitrary comparison operators
-- @skip[non-goal:explain-plan]: EXPLAIN (costs off) subplan / initplan plan checks

-- @include _test_setup.sql

-- Scalar subqueries (single row, empty -> NULL, >1 row -> SQLSTATE 21000)
SELECT 1 AS one WHERE 1 IN (SELECT 1);
SELECT 1 AS zero WHERE 1 NOT IN (SELECT 1);
SELECT (SELECT MAX(unique1) FROM onek) AS max_u1, (SELECT MIN(unique1) FROM onek) AS min_u1;
SELECT (SELECT unique1 FROM onek WHERE unique1 < 0) AS empty_scalar;
-- @sqlstate
SELECT (SELECT unique1 FROM onek WHERE unique1 < 3) AS multi_row_err;

-- IN and NOT IN subqueries
SELECT id, f1 FROM int4_tbl
  WHERE f1 IN (SELECT f1 FROM int2_tbl)
  ORDER BY id;

SELECT id, f1 FROM int4_tbl
  WHERE f1 NOT IN (SELECT f1 FROM int2_tbl)
  ORDER BY id;

-- NULL 3VL in IN vs NOT IN subqueries (classic SQL edge case!)
DROP TABLE IF EXISTS pg_sub_a;
DROP TABLE IF EXISTS pg_sub_b;
CREATE TABLE pg_sub_a (id BIGINT PRIMARY KEY, v BIGINT);
CREATE TABLE pg_sub_b (id BIGINT PRIMARY KEY, v BIGINT);
INSERT INTO pg_sub_a VALUES (1, 10), (2, 20), (3, 30), (4, NULL);
INSERT INTO pg_sub_b VALUES (1, 10), (2, 20), (3, NULL);

-- IN with NULL in subquery still matches known members (10, 20)
SELECT id, v FROM pg_sub_a WHERE v IN (SELECT v FROM pg_sub_b) ORDER BY id;
-- NOT IN with NULL in subquery evaluates to UNKNOWN/FALSE for every row -> empty set
SELECT id, v FROM pg_sub_a WHERE v NOT IN (SELECT v FROM pg_sub_b) ORDER BY id;
-- NOT IN when subquery filters out NULLs matches non-null non-members (30)
SELECT id, v FROM pg_sub_a WHERE v NOT IN (SELECT v FROM pg_sub_b WHERE v IS NOT NULL) ORDER BY id;
-- NOT IN empty subquery matches all rows (including NULLs)
SELECT id, v FROM pg_sub_a WHERE v NOT IN (SELECT v FROM pg_sub_b WHERE id < 0) ORDER BY id;

-- Uncorrelated EXISTS and NOT EXISTS
SELECT id, v FROM pg_sub_a WHERE EXISTS (SELECT 1 FROM pg_sub_b WHERE v = 20) ORDER BY id;
SELECT id, v FROM pg_sub_a WHERE EXISTS (SELECT 1 FROM pg_sub_b WHERE v = 999) ORDER BY id;
SELECT id, v FROM pg_sub_a WHERE NOT EXISTS (SELECT 1 FROM pg_sub_b WHERE v = 999) ORDER BY id;
SELECT id, v FROM pg_sub_a WHERE NOT EXISTS (SELECT 1 FROM pg_sub_b WHERE v IS NULL) ORDER BY id;

-- Scalar subquery in WHERE comparison
SELECT unique1, four FROM onek
  WHERE unique1 > (SELECT AVG(unique1) FROM onek)
  ORDER BY unique1;

-- Derived tables (subqueries in FROM) with aggregation and joins
SELECT sub.four, sub.cnt, sub.total
  FROM (
      SELECT four, COUNT(*) AS cnt, SUM(unique1) AS total
      FROM onek
      GROUP BY four
  ) AS sub
  WHERE sub.total > 100
  ORDER BY sub.four;

SELECT a.unique1, b.max_u1
  FROM onek a
  INNER JOIN (SELECT four, MAX(unique1) AS max_u1 FROM onek GROUP BY four) b
    ON a.four = b.four AND a.unique1 = b.max_u1
  ORDER BY a.four;

-- Inner derived-table column must shadow outer column of the same name
SELECT (SELECT COUNT(*) FROM (SELECT 1 AS id) d WHERE id = 1) AS inner_shadow
  FROM pg_sub_a
  WHERE id = 1;

DROP TABLE pg_sub_b;
DROP TABLE pg_sub_a;

-- @include _test_teardown.sql
