-- Adapted from PostgreSQL pg_regress: refs/postgres/src/test/regress/sql/float8.sql
-- Covers IEEE 754 float8 arithmetic, comparisons, math functions, casts, and division by zero.

-- @skip[non-goal:pg-internal-funcs]: pg_input_is_valid, pg_input_error_info, trig/hyperbolic/erf/gamma functions
-- @skip[non-goal:special-float]: Infinity / -Infinity / NaN float8 text literals and Ryu bit-pattern subnormal tests

DROP TABLE IF EXISTS pg_float8_tbl;
CREATE TABLE pg_float8_tbl (id BIGINT PRIMARY KEY, f1 DOUBLE PRECISION);

INSERT INTO pg_float8_tbl VALUES (1, 0.0);
INSERT INTO pg_float8_tbl VALUES (2, -34.84);
INSERT INTO pg_float8_tbl VALUES (3, -1004.30);
INSERT INTO pg_float8_tbl VALUES (4, -1.2345678901234e+200);
INSERT INTO pg_float8_tbl VALUES (5, -1.2345678901234e-200);
INSERT INTO pg_float8_tbl VALUES (6, 123.456);

-- Invalid inputs
-- @sqlstate
SELECT CAST('xyz' AS DOUBLE PRECISION);
-- @sqlstate
SELECT CAST('' AS DOUBLE PRECISION);

SELECT id, f1 FROM pg_float8_tbl WHERE id IN (1, 2, 3, 6) ORDER BY id;

-- Comparisons
SELECT id, f1 FROM pg_float8_tbl WHERE f1 <> 1004.3 ORDER BY id;
SELECT id, f1 FROM pg_float8_tbl WHERE f1 < 0.0 ORDER BY id;
SELECT id, f1 FROM pg_float8_tbl WHERE f1 <= 0.0 ORDER BY id;
SELECT id, f1 FROM pg_float8_tbl WHERE f1 > -100.0 ORDER BY id;
SELECT id, f1 FROM pg_float8_tbl WHERE f1 >= -34.84 ORDER BY id;

-- Arithmetic
SELECT id, f1 + 10.5 AS plus_val, f1 - 10.5 AS minus_val FROM pg_float8_tbl WHERE id IN (1, 2, 3, 6) ORDER BY id;
SELECT id, f1 * 2.0 AS mul_val, f1 / 2.0 AS div_val FROM pg_float8_tbl WHERE id IN (1, 2, 3, 6) ORDER BY id;
SELECT id, -f1 AS neg_val FROM pg_float8_tbl WHERE id IN (2, 3, 6) ORDER BY id;

-- Division by zero
-- @sqlstate
SELECT CAST(1.0 AS DOUBLE PRECISION) / CAST(0.0 AS DOUBLE PRECISION);

-- Math functions: abs, ceil/ceiling, floor, round, sqrt, power, ln, exp
SELECT id, ABS(f1) FROM pg_float8_tbl WHERE id IN (1, 2, 3, 6) ORDER BY id;
SELECT id, CEIL(f1), CEILING(f1), FLOOR(f1) FROM pg_float8_tbl WHERE id IN (1, 2, 3, 6) ORDER BY id;
SELECT ROUND(CAST(2.3 AS DOUBLE PRECISION)), ROUND(CAST(2.7 AS DOUBLE PRECISION)), ROUND(CAST(-2.7 AS DOUBLE PRECISION));
SELECT SQRT(CAST(64.0 AS DOUBLE PRECISION)), SQRT(CAST(0.0 AS DOUBLE PRECISION));
SELECT POWER(CAST(2.0 AS DOUBLE PRECISION), CAST(10.0 AS DOUBLE PRECISION));
SELECT POWER(CAST(9.0 AS DOUBLE PRECISION), CAST(0.5 AS DOUBLE PRECISION));
SELECT EXP(CAST(0.0 AS DOUBLE PRECISION)), LN(CAST(1.0 AS DOUBLE PRECISION));

-- Negative sqrt error
-- @sqlstate
SELECT SQRT(CAST(-1.0 AS DOUBLE PRECISION));
-- Non-positive ln error
-- @sqlstate
SELECT LN(CAST(0.0 AS DOUBLE PRECISION));
-- @sqlstate
SELECT LN(CAST(-2.0 AS DOUBLE PRECISION));

-- Ties-to-even round(float8) and IEEE 754 NaN / Infinity total order
SELECT ROUND(2.5::float8), ROUND(0.5::float8), ROUND(3.5::float8);
SELECT 'NaN'::float8 = 'NaN'::float8, 'NaN'::float8 > 1e308, 'Infinity'::float8 > 1, '-Infinity'::float8 < -1e308;

-- Aggregates on float8
SELECT COUNT(*), MIN(f1), MAX(f1), SUM(f1) FROM pg_float8_tbl WHERE id IN (1, 2, 3, 6);

DROP TABLE pg_float8_tbl;
