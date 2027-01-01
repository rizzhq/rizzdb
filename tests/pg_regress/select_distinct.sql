-- Adapted from PostgreSQL pg_regress (src/test/regress/sql/select_distinct.sql)
-- Covers SELECT DISTINCT on single/multi columns, expressions, NULLs, ORDER BY, and DISTINCT + LIMIT.

-- @skip[non-goal:explain-plan]: EXPLAIN (costs off) hash/sort distinct plan-choice tests
-- @skip[non-goal:composite-types]: DISTINCT over composite types

-- @include _test_setup.sql

SELECT DISTINCT two FROM onek ORDER BY two;
SELECT DISTINCT four FROM onek ORDER BY four;
SELECT DISTINCT ten FROM onek ORDER BY ten;
SELECT DISTINCT string4 FROM onek ORDER BY string4;

SELECT DISTINCT two, four FROM onek ORDER BY two, four;
SELECT DISTINCT two, string4 FROM onek ORDER BY two, string4;
SELECT DISTINCT two, four, string4 FROM onek WHERE unique1 < 20 ORDER BY two, four, string4;

-- DISTINCT on expressions
SELECT DISTINCT (unique1 % 5) AS bucket FROM onek ORDER BY bucket;
SELECT DISTINCT UPPER(string4) AS up4 FROM onek ORDER BY up4;

-- DISTINCT with NULLs (multiple NULLs collapse into a single NULL row)
DROP TABLE IF EXISTS pg_dist_tbl;
CREATE TABLE pg_dist_tbl (id BIGINT PRIMARY KEY, a BIGINT, b TEXT);
INSERT INTO pg_dist_tbl VALUES
    (1, 1, 'a'), (2, 1, 'a'), (3, 1, NULL), (4, 1, NULL),
    (5, NULL, 'a'), (6, NULL, 'a'), (7, NULL, NULL), (8, NULL, NULL),
    (9, 2, 'b');

SELECT DISTINCT a FROM pg_dist_tbl ORDER BY a ASC NULLS LAST;
SELECT DISTINCT b FROM pg_dist_tbl ORDER BY b ASC NULLS FIRST;
SELECT DISTINCT a, b FROM pg_dist_tbl ORDER BY a ASC NULLS LAST, b ASC NULLS LAST;

-- DISTINCT combined with LIMIT / OFFSET
SELECT DISTINCT ten FROM onek ORDER BY ten ASC LIMIT 4 OFFSET 2;

-- DISTINCT on empty result set
SELECT DISTINCT two FROM onek WHERE unique1 < 0;

-- SELECT DISTINCT matches expression and subquery ORDER BY against select list
SELECT DISTINCT (SELECT 1) ORDER BY (SELECT 1);
SELECT DISTINCT (a + 1) FROM pg_dist_tbl ORDER BY (a + 1) ASC NULLS LAST;

-- SELECT DISTINCT requires ORDER BY expressions in select list (SQLSTATE 42P10)
-- @sqlstate
SELECT DISTINCT a FROM pg_dist_tbl ORDER BY id;

DROP TABLE pg_dist_tbl;

-- @include _test_teardown.sql
