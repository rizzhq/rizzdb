-- Adapted from PostgreSQL pg_regress: refs/postgres/src/test/regress/sql/int4.sql
-- Covers native 32-bit integer (INT / INTEGER / INT4) storage, width-preserving arithmetic,
-- overflow checks, literal typing, pg_typeof, ordered indexes, and aggregates.

-- @skip[non-goal:pg-internal-funcs]: pg_input_is_valid, pg_input_error_info, bit/bitwise operators

DROP TABLE IF EXISTS pg_int4_tbl;
CREATE TABLE pg_int4_tbl (id INT PRIMARY KEY, f1 INTEGER);

INSERT INTO pg_int4_tbl VALUES (1, 0);
INSERT INTO pg_int4_tbl VALUES (2, 123456);
INSERT INTO pg_int4_tbl VALUES (3, -123456);
INSERT INTO pg_int4_tbl VALUES (4, 2147483647);
INSERT INTO pg_int4_tbl VALUES (5, -2147483648);

CREATE INDEX pg_int4_f1_idx ON pg_int4_tbl (f1);

-- Invalid inputs and range bounds
-- @sqlstate
INSERT INTO pg_int4_tbl VALUES (6, 2147483648);
-- @sqlstate
INSERT INTO pg_int4_tbl VALUES (7, -2147483649);
-- @sqlstate
SELECT CAST('2147483648' AS INT);
-- @sqlstate
SELECT CAST('-2147483649' AS INT);
-- @sqlstate
SELECT CAST('abc' AS INT);

SELECT id, f1 FROM pg_int4_tbl ORDER BY id;
SELECT id, f1 FROM pg_int4_tbl ORDER BY f1, id;

-- Comparisons and index scans
SELECT id, f1 FROM pg_int4_tbl WHERE f1 = 123456 ORDER BY id;
SELECT id, f1 FROM pg_int4_tbl WHERE f1 <> 0 ORDER BY id;
SELECT id, f1 FROM pg_int4_tbl WHERE f1 < 0 ORDER BY id;
SELECT id, f1 FROM pg_int4_tbl WHERE f1 <= 0 ORDER BY id;
SELECT id, f1 FROM pg_int4_tbl WHERE f1 > 0 ORDER BY id;
SELECT id, f1 FROM pg_int4_tbl WHERE f1 >= 123456 ORDER BY id;

-- Literal typing and pg_typeof
SELECT pg_typeof(0), pg_typeof(2147483647), pg_typeof(-2147483648),
       pg_typeof(2147483648), pg_typeof(-2147483649),
       pg_typeof(NULL), pg_typeof('hello'), pg_typeof(true),
       pg_typeof(1.5), pg_typeof(1.5::real), pg_typeof(1.5::double precision);

-- pg_typeof evaluates its argument (strict semantics)
-- @sqlstate
SELECT pg_typeof(1 / 0);

-- Width-preserving int4 arithmetic
SELECT pg_typeof(1 + 2), pg_typeof(1 - 2), pg_typeof(2 * 3), pg_typeof(5 / 2), pg_typeof(5 % 2);
SELECT pg_typeof(f1 + 1), pg_typeof(f1 + 1::bigint), pg_typeof(f1 + 0.5::real)
  FROM pg_int4_tbl WHERE id = 1;
SELECT id, f1 + 1 AS plus1, f1 - 1 AS minus1, f1 * 2 AS doubled, f1 / 100 AS div100, f1 % 100 AS mod100
  FROM pg_int4_tbl WHERE id <= 3 ORDER BY id;
SELECT id, -f1 AS neg_f1, ABS(f1) AS abs_f1 FROM pg_int4_tbl WHERE id <= 4 ORDER BY id;

-- Overflow checks in int4 width
-- @sqlstate
SELECT 2147483647 + 1;
-- @sqlstate
SELECT -2147483648 - 1;
-- @sqlstate
SELECT 100000 * 100000;
-- @sqlstate
SELECT -((-2147483648)::int);
-- @sqlstate
SELECT -f1 FROM pg_int4_tbl WHERE id = 5;
-- @sqlstate
SELECT (-2147483648) / (-1);
-- @sqlstate
SELECT ABS(-2147483648);
SELECT (-2147483648) % (-1);
-- @sqlstate
SELECT 10 / 0;
-- @sqlstate
SELECT 10 % 0;

-- Mixed promotions widen to bigint / double precision
SELECT 2147483647 + 1::bigint, pg_typeof(2147483647 + 1::bigint);
SELECT 2147483647::int + 1.5::real, pg_typeof(2147483647::int + 1.5::real);

-- Aggregates: SUM(int4) -> bigint (avoids int4 overflow), MIN/MAX -> int4
SELECT COUNT(*), SUM(f1), pg_typeof(SUM(f1)), MIN(f1), pg_typeof(MIN(f1)), MAX(f1), pg_typeof(MAX(f1))
  FROM pg_int4_tbl;
SELECT SUM(f1) FROM pg_int4_tbl WHERE id IN (2, 4);

-- generate_series int4 vs int8 typing
SELECT g, pg_typeof(g) FROM generate_series(1, 3) AS g ORDER BY g;
SELECT g, pg_typeof(g) FROM generate_series(2147483647, 2147483649) AS g ORDER BY g;

DROP TABLE pg_int4_tbl;
