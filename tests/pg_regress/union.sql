-- Adapted from PostgreSQL pg_regress: refs/postgres/src/test/regress/sql/union.sql
-- Covers UNION (deduplicating), UNION ALL (bag), multi-branch UNIONs, NULL deduplication,
-- ORDER BY / LIMIT over UNION results, and UNION with table queries & aggregates.

-- @skip[planned:ISS-hxbe]: INTERSECT, INTERSECT ALL, EXCEPT, EXCEPT ALL set operations
-- @skip[non-goal:explain-plan]: EXPLAIN (costs off) append / merge-append plan tests
-- @skip[planned:ISS-bkqg]: UNION across heterogeneous composite/array/domain types

-- @include _test_setup.sql

-- Basic constant UNION and UNION ALL
SELECT 1 AS two UNION SELECT 2 ORDER BY 1;
SELECT 1 AS one UNION SELECT 1 ORDER BY 1;
SELECT 1 AS two UNION ALL SELECT 2 ORDER BY 1;
SELECT 1 AS two UNION ALL SELECT 1 ORDER BY 1;
SELECT 1 AS three UNION SELECT 2 UNION SELECT 3 ORDER BY 1;
SELECT 1 AS two UNION SELECT 2 UNION SELECT 2 ORDER BY 1;
SELECT 1 AS three UNION SELECT 2 UNION ALL SELECT 2 ORDER BY 1;

-- NULL deduplication in UNION vs preservation in UNION ALL
SELECT NULL AS v UNION SELECT NULL;
SELECT NULL AS v UNION ALL SELECT NULL;
SELECT 1 AS v UNION SELECT NULL UNION SELECT 1 ORDER BY 1 ASC NULLS LAST;

-- Table-backed UNION and UNION ALL across int4_tbl / int2_tbl / onek
SELECT f1 AS five FROM int2_tbl
  UNION
  SELECT f1 FROM int4_tbl
  ORDER BY 1;

SELECT f1 AS ten FROM int2_tbl
  UNION ALL
  SELECT f1 FROM int4_tbl
  ORDER BY 1;

SELECT four AS g FROM onek WHERE unique1 < 8
  UNION
  SELECT four FROM onek WHERE unique1 >= 24
  ORDER BY 1;

SELECT unique1, string4 FROM onek WHERE unique1 < 4
  UNION ALL
  SELECT unique1, string4 FROM onek WHERE unique1 >= 28
  ORDER BY unique1 DESC
  LIMIT 5 OFFSET 1;

-- UNION of grouped aggregates
SELECT 'low' AS bucket, COUNT(*) AS cnt, SUM(unique1) AS s FROM onek WHERE unique1 < 16
  UNION ALL
  SELECT 'high' AS bucket, COUNT(*) AS cnt, SUM(unique1) AS s FROM onek WHERE unique1 >= 16
  ORDER BY bucket;

-- Type unification and mixed-scale numeric deduplication in UNION
SELECT 1 AS n UNION SELECT 1.0;
SELECT 1.0 AS n UNION SELECT 1.00;
SELECT 1 AS n UNION ALL SELECT 1 UNION SELECT 1.0;

-- Mismatched column counts in UNION must fail
SELECT 1, 2 UNION SELECT 3;

-- @include _test_teardown.sql
