-- Adapted from PostgreSQL pg_regress: refs/postgres/src/test/regress/sql/aggregates.sql
-- Covers COUNT(*)/COUNT(col)/COUNT(DISTINCT col), SUM/AVG/MIN/MAX (including DISTINCT & NUMERIC),
-- empty-set aggregates, NULL handling, GROUP BY multi-column/expressions, and CASE inside aggregates.

-- @skip[non-goal:custom-aggregates]: CREATE AGGREGATE, ordered-set aggregates (PERCENTILE_CONT/WITHIN GROUP)
-- @skip[planned:ISS-bkqg]: array_agg(... ORDER BY ...), string_agg(... ORDER BY ...), bit_and/bit_or/bool_and/bool_or

-- @include _test_setup.sql

-- Basic global aggregates on int4_tbl, int8_tbl, float8_tbl, onek
SELECT COUNT(*), COUNT(f1), SUM(f1), MIN(f1), MAX(f1) FROM int4_tbl;
SELECT COUNT(*), AVG(f1), SUM(f1), MIN(f1), MAX(f1) FROM float8_tbl;
SELECT COUNT(*), COUNT(DISTINCT four), COUNT(DISTINCT ten), SUM(unique1), MIN(unique1), MAX(unique1) FROM onek;

-- Empty input set semantics: COUNT -> 0, SUM/AVG/MIN/MAX -> NULL
SELECT COUNT(*), COUNT(unique1), SUM(unique1), AVG(unique1), MIN(unique1), MAX(unique1)
  FROM onek WHERE unique1 < 0;

-- DISTINCT aggregates and NULL exclusion
DROP TABLE IF EXISTS pg_agg_tbl;
CREATE TABLE pg_agg_tbl (
    id BIGINT PRIMARY KEY,
    grp TEXT,
    v BIGINT,
    amt NUMERIC(12, 2)
);
INSERT INTO pg_agg_tbl VALUES
    (1, 'a', 10, 1.50),
    (2, 'a', 10, 1.50),
    (3, 'a', 20, 3.00),
    (4, 'a', NULL, NULL),
    (5, 'b', 5, 10.00),
    (6, 'b', 15, 20.00),
    (7, 'c', NULL, NULL),
    (8, NULL, 7, 2.25),
    (9, NULL, 7, 2.25);

SELECT
    COUNT(*) AS cnt_all,
    COUNT(v) AS cnt_v,
    COUNT(DISTINCT v) AS cnt_dv,
    SUM(v) AS sum_v,
    SUM(DISTINCT v) AS sum_dv,
    AVG(amt) AS avg_amt,
    AVG(DISTINCT amt) AS avg_damt,
    MIN(v) AS min_v,
    MAX(v) AS max_v
  FROM pg_agg_tbl;

-- Grouped aggregates including NULL group and all-NULL value group
SELECT
    grp,
    COUNT(*) AS cnt_all,
    COUNT(v) AS cnt_v,
    COUNT(DISTINCT v) AS cnt_dv,
    SUM(v) AS sum_v,
    SUM(amt) AS sum_amt,
    AVG(amt) AS avg_amt,
    MIN(v) AS min_v,
    MAX(v) AS max_v
  FROM pg_agg_tbl
  GROUP BY grp
  ORDER BY grp ASC NULLS LAST;

-- Aggregates over expressions and conditional CASE inside SUM/COUNT
SELECT
    grp,
    SUM(COALESCE(v, 0) * 2) AS sum_2v,
    SUM(CASE WHEN v >= 10 THEN v ELSE 0 END) AS sum_ge10,
    COUNT(CASE WHEN amt IS NOT NULL THEN 1 END) AS non_null_amt
  FROM pg_agg_tbl
  GROUP BY grp
  ORDER BY grp ASC NULLS LAST;

-- Aggregate FILTER (WHERE ...) clauses (global, grouped, DISTINCT, empty match, NULL predicate)
SELECT
    COUNT(*) FILTER (WHERE v >= 10) AS cnt_ge10,
    COUNT(v) FILTER (WHERE grp = 'a') AS cnt_a,
    COUNT(DISTINCT v) FILTER (WHERE v IS NOT NULL) AS cnt_dist_nn,
    SUM(v) FILTER (WHERE v > 100) AS sum_empty,
    AVG(amt) FILTER (WHERE grp IN ('a', 'b')) AS avg_ab,
    MIN(v) FILTER (WHERE v > 5) AS min_gt5,
    MAX(v) FILTER (WHERE v < 15) AS max_lt15
  FROM pg_agg_tbl;

SELECT
    grp,
    COUNT(*) FILTER (WHERE v >= 10) AS cnt_ge10,
    COUNT(DISTINCT v) FILTER (WHERE v >= 10) AS cnt_d_ge10,
    SUM(v) FILTER (WHERE v >= 10) AS sum_ge10,
    SUM(amt) FILTER (WHERE v IS NOT NULL) AS sum_amt_nn
  FROM pg_agg_tbl
  GROUP BY grp
  ORDER BY grp ASC NULLS LAST;

-- Multi-column GROUP BY over onek
SELECT two, four, COUNT(*) AS cnt, MIN(unique1) AS lo, MAX(unique1) AS hi, SUM(unique1) AS total
  FROM onek
  GROUP BY two, four
  ORDER BY two, four;

-- MIN / MAX on TEXT
SELECT MIN(stringu1), MAX(stringu1), MIN(string4), MAX(string4) FROM onek;

DROP TABLE pg_agg_tbl;

-- @include _test_teardown.sql
