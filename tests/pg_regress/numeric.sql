-- Adapted from PostgreSQL pg_regress: refs/postgres/src/test/regress/sql/numeric.sql
-- Covers exact NUMERIC(p, s) arithmetic, division scale, rounding, casts, aggregates, and bounds.

-- @skip[non-goal:special-numeric]: NaN / Infinity numeric literals and >38-digit arbitrary-precision numeric
-- @skip[non-goal:fixed-division-scale]: numeric division keeps at least 16 fractional digits on every path instead of PostgreSQL's per-value select_div_scale (1.00 / 3 has 16 digits, not 20); compared here after round(..., 16)
-- @skip[non-goal:fixed-avg-scale]: AVG(numeric(p, s)) has one scale, max(s, 16) within the input's integer digits, instead of PostgreSQL's per-value select_div_scale; compared here after round(..., 8)
-- @skip[non-goal:pg-internal-funcs]: pg_input_is_valid, width_bucket, min_scale, trim_scale, numeric_send

DROP TABLE IF EXISTS pg_num_data;
CREATE TABLE pg_num_data (id BIGINT PRIMARY KEY, val NUMERIC(20, 6));

INSERT INTO pg_num_data VALUES (0, 0.0);
INSERT INTO pg_num_data VALUES (1, 0.000001);
INSERT INTO pg_num_data VALUES (2, -0.000001);
INSERT INTO pg_num_data VALUES (3, 1.0);
INSERT INTO pg_num_data VALUES (4, -1.0);
INSERT INTO pg_num_data VALUES (5, 123456.789012);
INSERT INTO pg_num_data VALUES (6, -123456.789012);
INSERT INTO pg_num_data VALUES (7, 999999999999.999999);
INSERT INTO pg_num_data VALUES (8, NULL);

SELECT id, val FROM pg_num_data ORDER BY id;

-- Addition, subtraction, multiplication
SELECT a.id, b.id, a.val + b.val AS s
  FROM pg_num_data a, pg_num_data b
  WHERE a.id <= 5 AND b.id <= 5
  ORDER BY a.id, b.id;

SELECT a.id, b.id, a.val - b.val AS d
  FROM pg_num_data a, pg_num_data b
  WHERE a.id <= 5 AND b.id <= 5
  ORDER BY a.id, b.id;

SELECT a.id, b.id, a.val * b.val AS p
  FROM pg_num_data a, pg_num_data b
  WHERE a.id <= 5 AND b.id <= 5
  ORDER BY a.id, b.id;

-- PostgreSQL select_div_scale exact division and half-away-from-zero rounding
SELECT round(1.00 / 3, 16);
SELECT 10.00 / 3;
SELECT 0.00 / 3;
SELECT 100.00 / 7;
SELECT round(CAST(1.00 AS NUMERIC(10, 2)) / CAST(3.00 AS NUMERIC(10, 2)), 16);
SELECT round(CAST(-1.00 AS NUMERIC(10, 2)) / CAST(3.00 AS NUMERIC(10, 2)), 16);
SELECT CAST(100.00 AS NUMERIC(10, 2)) / CAST(4.00 AS NUMERIC(10, 2));
SELECT ROUND(CAST(2.345 AS NUMERIC(10, 3)), 2);
SELECT ROUND(CAST(2.355 AS NUMERIC(10, 3)), 2);
SELECT ROUND(CAST(-2.345 AS NUMERIC(10, 3)), 2);
SELECT ROUND(CAST(-2.355 AS NUMERIC(10, 3)), 2);
SELECT CAST(2.345 AS NUMERIC(5, 2)), CAST(-2.345 AS NUMERIC(5, 2));
SELECT CAST(2.5 AS NUMERIC(5, 0)), CAST(-2.5 AS NUMERIC(5, 0));

-- Division by zero
-- @sqlstate
SELECT CAST(1.00 AS NUMERIC(10, 2)) / CAST(0.00 AS NUMERIC(10, 2));

-- Overflow on NUMERIC(p, s) assignment
DROP TABLE IF EXISTS pg_num_bounds;
CREATE TABLE pg_num_bounds (id BIGINT PRIMARY KEY, n NUMERIC(5, 2));
INSERT INTO pg_num_bounds VALUES (1, 999.99);
INSERT INTO pg_num_bounds VALUES (2, -999.99);
INSERT INTO pg_num_bounds VALUES (3, 1.235);
INSERT INTO pg_num_bounds VALUES (4, -1.235);
-- @sqlstate
INSERT INTO pg_num_bounds VALUES (5, 1000.00);
-- @sqlstate
INSERT INTO pg_num_bounds VALUES (6, -1000.00);
SELECT id, n FROM pg_num_bounds ORDER BY id;

-- Scientific notation text casts & wide 38-digit precision
SELECT CAST('1E-7' AS NUMERIC(20, 10));
SELECT CAST('4E+8' AS NUMERIC(20, 2));
SELECT CAST('12345678901234567890123456789012.345678' AS NUMERIC(38, 6));
SELECT CAST('12345678901234567890123456789012.345678' AS NUMERIC(38, 6)) + CAST('0.000001' AS NUMERIC(38, 6));

-- Aggregates: SUM, AVG (exact numeric), MIN, MAX, COUNT
SELECT COUNT(*), COUNT(val), SUM(val), round(AVG(val), 8), MIN(val), MAX(val) FROM pg_num_data;
SELECT SUM(n), AVG(n), MIN(n), MAX(n) FROM pg_num_bounds;
SELECT AVG(n) FROM (VALUES (1.00::NUMERIC(10, 2)), (1.00::NUMERIC(10, 2)), (0.50::NUMERIC(10, 2))) AS t(n);

-- Comparisons and ORDER BY with NULLs
SELECT id, val FROM pg_num_data ORDER BY val ASC NULLS LAST, id ASC;
SELECT id, val FROM pg_num_data ORDER BY val DESC NULLS FIRST, id ASC;

-- Decimal generate_series(start, stop [, step])
SELECT g FROM generate_series(1.5, 3) g;
SELECT g FROM generate_series(1, 3.5) g;
SELECT g FROM generate_series(3.0, 1.0, -0.5) g;
SELECT g FROM generate_series(1.5, 2.5, 0.25) g;
SELECT g FROM generate_series(1.5, 3.0, -1) g;
SELECT g FROM generate_series(1.5, NULL) g;
-- @sqlstate
SELECT g FROM generate_series(1.5, 3.0, 0) g;

DROP TABLE pg_num_bounds;
DROP TABLE pg_num_data;
