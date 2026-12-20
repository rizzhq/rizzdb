-- Adapted from PostgreSQL pg_regress: refs/postgres/src/test/regress/sql/int2.sql
-- Covers native 16-bit integer (SMALLINT / INT2) storage, width-preserving arithmetic,
-- overflow checks, mixed promotions, pg_typeof, ordered indexes, and aggregates.

-- @skip[non-goal:pg-internal-funcs]: pg_input_is_valid, pg_input_error_info, bit/bitwise operators

DROP TABLE IF EXISTS pg_int2_tbl;
CREATE TABLE pg_int2_tbl (id SMALLINT PRIMARY KEY, f1 SMALLINT);

INSERT INTO pg_int2_tbl VALUES (1, 0);
INSERT INTO pg_int2_tbl VALUES (2, 1234);
INSERT INTO pg_int2_tbl VALUES (3, -1234);
INSERT INTO pg_int2_tbl VALUES (4, 32767);
INSERT INTO pg_int2_tbl VALUES (5, -32768);

CREATE INDEX pg_int2_f1_idx ON pg_int2_tbl (f1);

-- Invalid inputs and range bounds
-- @sqlstate
INSERT INTO pg_int2_tbl VALUES (6, 32768);
-- @sqlstate
INSERT INTO pg_int2_tbl VALUES (7, -32769);
-- @sqlstate
SELECT CAST('32768' AS SMALLINT);
-- @sqlstate
SELECT CAST('-32769' AS SMALLINT);
-- @sqlstate
SELECT CAST('abc' AS SMALLINT);

SELECT id, f1 FROM pg_int2_tbl ORDER BY id;
SELECT id, f1 FROM pg_int2_tbl ORDER BY f1, id;

-- Comparisons and index scans
SELECT id, f1 FROM pg_int2_tbl WHERE f1 = 1234 ORDER BY id;
SELECT id, f1 FROM pg_int2_tbl WHERE f1 <> 0 ORDER BY id;
SELECT id, f1 FROM pg_int2_tbl WHERE f1 < 0 ORDER BY id;
SELECT id, f1 FROM pg_int2_tbl WHERE f1 <= 0 ORDER BY id;
SELECT id, f1 FROM pg_int2_tbl WHERE f1 > 0 ORDER BY id;
SELECT id, f1 FROM pg_int2_tbl WHERE f1 >= 1234 ORDER BY id;
SELECT id, f1 FROM pg_int2_tbl WHERE f1 BETWEEN -1234 AND 1234 ORDER BY id;

-- Width-preserving int2 arithmetic and pg_typeof
SELECT pg_typeof(f1), pg_typeof(f1 + 1::smallint), pg_typeof(f1 + 1), pg_typeof(f1 + 1::bigint)
  FROM pg_int2_tbl WHERE id = 1;
SELECT pg_typeof(1::smallint + 2::smallint), pg_typeof(1::smallint * 2::smallint),
       pg_typeof(1::smallint - 2::smallint), pg_typeof(5::smallint / 2::smallint),
       pg_typeof(5::smallint % 2::smallint), pg_typeof(-1::smallint), pg_typeof(ABS(-1::smallint));
SELECT id, f1 + 1::smallint AS plus1, f1 - 1::smallint AS minus1 FROM pg_int2_tbl WHERE id <= 3 ORDER BY id;
SELECT id, f1 * 2::smallint AS doubled, f1 / 10::smallint AS div10, f1 % 10::smallint AS mod10
  FROM pg_int2_tbl WHERE id <= 3 ORDER BY id;
SELECT id, -f1 AS neg_f1, ABS(f1) AS abs_f1 FROM pg_int2_tbl WHERE id <= 4 ORDER BY id;

-- Overflow checks in int2 width
-- @sqlstate
SELECT 32767::smallint + 1::smallint;
-- @sqlstate
SELECT (-32768)::smallint - 1::smallint;
-- @sqlstate
SELECT 200::smallint * 200::smallint;
-- @sqlstate
SELECT -((-32768)::smallint);
-- @sqlstate
SELECT (-32768)::smallint / (-1)::smallint;
-- @sqlstate
SELECT ABS((-32768)::smallint);
SELECT (-32768)::smallint % (-1)::smallint;
-- @sqlstate
SELECT 1::smallint / 0::smallint;
-- @sqlstate
SELECT 1::smallint % 0::smallint;

-- Mixed promotions widen without int2 overflow
SELECT 32767::smallint + 1, pg_typeof(32767::smallint + 1);
SELECT 32767::smallint + 1::bigint, pg_typeof(32767::smallint + 1::bigint);
SELECT 1::smallint + 0.5::real, pg_typeof(1::smallint + 0.5::real);
SELECT 1::smallint + 0.5::double precision, pg_typeof(1::smallint + 0.5::double precision);

-- Aggregates: SUM(smallint) -> bigint (no int2 overflow), MIN/MAX -> smallint
SELECT COUNT(*), SUM(f1), pg_typeof(SUM(f1)), MIN(f1), pg_typeof(MIN(f1)), MAX(f1), pg_typeof(MAX(f1))
  FROM pg_int2_tbl;
SELECT SUM(f1) FROM pg_int2_tbl WHERE f1 > 0;

-- Casts
SELECT CAST(1.4::double precision AS SMALLINT), CAST(1.6::double precision AS SMALLINT);
SELECT CAST(-1.4::double precision AS SMALLINT), CAST(-1.6::double precision AS SMALLINT);
SELECT CAST(32767::smallint AS TEXT), CAST(32767::smallint AS INT), CAST(32767::smallint AS BIGINT);

DROP TABLE pg_int2_tbl;
