-- Adapted from PostgreSQL pg_regress: refs/postgres/src/test/regress/sql/select_having.sql
-- Covers GROUP BY + HAVING with aggregates, ungrouped HAVING, NULL groups, WHERE + HAVING, and ORDER BY.

-- @skip[non-goal:grouping-sets]: GROUPING SETS / ROLLUP / CUBE clauses
-- @skip[planned:ISS-bkqg]: HAVING with array/string_agg ORDER BY

-- @include _test_setup.sql

DROP TABLE IF EXISTS pg_hav_tbl;
CREATE TABLE pg_hav_tbl (a BIGINT PRIMARY KEY, b BIGINT, c TEXT, d TEXT);
INSERT INTO pg_hav_tbl VALUES
    (0, 1, 'XXXX', 'A'),
    (1, 2, 'AAAA', 'b'),
    (2, 2, 'AAAA', 'c'),
    (3, 3, 'BBBB', 'D'),
    (4, 3, 'BBBB', 'e'),
    (5, 3, 'bbbb', 'F'),
    (6, 4, 'cccc', 'g'),
    (7, 4, 'cccc', 'h'),
    (8, 4, 'CCCC', 'I'),
    (9, 4, 'CCCC', 'j'),
    (10, NULL, 'NULLGRP', 'k'),
    (11, NULL, 'NULLGRP', 'l');

-- Basic GROUP BY + HAVING count/sum/min/max
SELECT b, c FROM pg_hav_tbl
  GROUP BY b, c
  HAVING COUNT(*) = 1
  ORDER BY b ASC NULLS LAST, c ASC;

SELECT b, c, COUNT(*) AS cnt FROM pg_hav_tbl
  GROUP BY b, c
  HAVING COUNT(*) >= 2
  ORDER BY b ASC NULLS LAST, c ASC;

SELECT b, COUNT(*) AS cnt, SUM(a) AS sum_a FROM pg_hav_tbl
  GROUP BY b
  HAVING SUM(a) > 5
  ORDER BY b ASC NULLS LAST;

-- Case-insensitive grouping expression + HAVING
SELECT LOWER(c) AS lc, COUNT(*) AS cnt FROM pg_hav_tbl
  GROUP BY LOWER(c)
  HAVING COUNT(*) >= 3
  ORDER BY lc;

-- WHERE combined with GROUP BY and HAVING
SELECT b, COUNT(*) AS cnt, MIN(a) AS min_a, MAX(a) AS max_a FROM pg_hav_tbl
  WHERE a >= 1 AND b IS NOT NULL
  GROUP BY b
  HAVING MAX(a) - MIN(a) >= 2
  ORDER BY b;

-- Ungrouped HAVING (global aggregate filter: matching and non-matching)
SELECT COUNT(*) FROM pg_hav_tbl HAVING COUNT(*) > 5;
SELECT COUNT(*) FROM pg_hav_tbl HAVING COUNT(*) > 100;
SELECT SUM(a) FROM pg_hav_tbl WHERE a < 0 HAVING COUNT(*) = 0;

-- HAVING over onek fixture
SELECT four, COUNT(*) AS cnt, SUM(unique1) AS s FROM onek
  GROUP BY four
  HAVING SUM(unique1) > 120
  ORDER BY four;

-- GROUP BY output-column ordinals (plain column, computed expression, and error SQLSTATEs)
SELECT b, COUNT(*) AS cnt FROM pg_hav_tbl
  GROUP BY 1
  ORDER BY 1 ASC NULLS LAST;

SELECT LOWER(c) AS lc, COUNT(*) AS cnt FROM pg_hav_tbl
  GROUP BY 1
  ORDER BY 1;

SELECT a % 3 AS bucket, COUNT(*) AS cnt FROM pg_hav_tbl
  GROUP BY 1
  ORDER BY 1;

SELECT b, COUNT(*) FROM pg_hav_tbl GROUP BY 0;
SELECT b, COUNT(*) FROM pg_hav_tbl GROUP BY 5;
SELECT COUNT(*) FROM pg_hav_tbl GROUP BY 1;

DROP TABLE pg_hav_tbl;

-- @include _test_teardown.sql
