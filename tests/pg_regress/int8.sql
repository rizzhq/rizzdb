-- Adapted from PostgreSQL pg_regress: refs/postgres/src/test/regress/sql/int8.sql
-- Covers 64-bit integer arithmetic, comparisons, overflow bounds, casts, and aggregates.

-- @skip[non-goal:pg-internal-funcs]: pg_input_is_valid, pg_input_error_info, gcd, lcm

DROP TABLE IF EXISTS pg_int8_tbl;
CREATE TABLE pg_int8_tbl (id BIGINT PRIMARY KEY, q1 BIGINT, q2 BIGINT);

INSERT INTO pg_int8_tbl VALUES (1, 123, 456);
INSERT INTO pg_int8_tbl VALUES (2, 123, 4567890123456789);
INSERT INTO pg_int8_tbl VALUES (3, 4567890123456789, 123);
INSERT INTO pg_int8_tbl VALUES (4, 4567890123456789, 4567890123456789);
INSERT INTO pg_int8_tbl VALUES (5, 4567890123456789, -4567890123456789);

-- Invalid inputs
-- @sqlstate
INSERT INTO pg_int8_tbl VALUES (6, CAST('9223372036854775808' AS BIGINT), 0);
-- @sqlstate
INSERT INTO pg_int8_tbl VALUES (7, CAST('-9223372036854775809' AS BIGINT), 0);
-- @sqlstate
INSERT INTO pg_int8_tbl VALUES (8, CAST('abc' AS BIGINT), 0);

SELECT q1, q2 FROM pg_int8_tbl ORDER BY id;

-- Comparisons
SELECT id, q1, q2 FROM pg_int8_tbl WHERE q1 = 4567890123456789 ORDER BY id;
SELECT id, q1, q2 FROM pg_int8_tbl WHERE q1 <> 4567890123456789 ORDER BY id;
SELECT id, q1, q2 FROM pg_int8_tbl WHERE q1 < 4567890123456789 ORDER BY id;
SELECT id, q1, q2 FROM pg_int8_tbl WHERE q1 <= 4567890123456789 ORDER BY id;
SELECT id, q1, q2 FROM pg_int8_tbl WHERE q1 > 123 ORDER BY id;
SELECT id, q1, q2 FROM pg_int8_tbl WHERE q1 >= 123 ORDER BY id;
SELECT id, q1, q2 FROM pg_int8_tbl WHERE q1 = q2 ORDER BY id;
SELECT id, q1, q2 FROM pg_int8_tbl WHERE q1 < q2 ORDER BY id;
SELECT id, q1, q2 FROM pg_int8_tbl WHERE q1 > q2 ORDER BY id;

-- Arithmetic (+, -, *, /, %)
SELECT id, q1 + q2 AS sum_val FROM pg_int8_tbl ORDER BY id;
SELECT id, q1 - q2 AS diff_val FROM pg_int8_tbl WHERE id <= 4 ORDER BY id;
SELECT id, q1 * 2 AS doubled FROM pg_int8_tbl ORDER BY id;
SELECT id, q1 / 10 AS div10, q1 % 10 AS mod10 FROM pg_int8_tbl ORDER BY id;
SELECT id, q2 / q1 AS q2_div_q1, q2 % q1 AS q2_mod_q1 FROM pg_int8_tbl ORDER BY id;
SELECT id, -q1 AS neg_q1, ABS(q2) AS abs_q2 FROM pg_int8_tbl ORDER BY id;

-- Bitwise operators and non-decimal/underscore literals
SELECT (123::BIGINT & 456::BIGINT), (123::BIGINT | 456::BIGINT), (123::BIGINT # 456::BIGINT), (~123::BIGINT);
SELECT (1::BIGINT << 40), (1024::BIGINT >> 3);
SELECT 0xFF, 0o77, 0b1010, 1_000_000;

-- Overflow and division by zero checks
-- @sqlstate
SELECT CAST(9223372036854775807 AS BIGINT) + 1;
-- @sqlstate
SELECT CAST(-9223372036854775808 AS BIGINT) - 1;
-- @sqlstate
SELECT -CAST(-9223372036854775808 AS BIGINT);
-- @sqlstate
SELECT CAST(-9223372036854775808 AS BIGINT) / -1;
SELECT CAST(-9223372036854775808 AS BIGINT) % -1;
-- @sqlstate
SELECT 10 / 0;
-- @sqlstate
SELECT 10 % 0;

-- Min / max boundaries
SELECT CAST('9223372036854775807' AS BIGINT) AS max_i64;
SELECT CAST('-9223372036854775808' AS BIGINT) AS min_i64;

-- Casts between int8, float8, numeric, text
SELECT CAST(1.4 AS DOUBLE PRECISION)::BIGINT, CAST(1.6 AS DOUBLE PRECISION)::BIGINT;
SELECT CAST(-1.4 AS DOUBLE PRECISION)::BIGINT, CAST(-1.6 AS DOUBLE PRECISION)::BIGINT;
SELECT CAST(123456789012345 AS TEXT), CAST('-42' AS BIGINT);
SELECT CAST(123.45 AS BIGINT), CAST(123.55 AS BIGINT), CAST(-123.55 AS BIGINT);

-- Aggregates on int8
SELECT COUNT(*), MIN(q1), MAX(q1), MIN(q2), MAX(q2) FROM pg_int8_tbl;

DROP TABLE pg_int8_tbl;
