-- Adapted from PostgreSQL pg_regress: refs/postgres/src/test/regress/sql/float4.sql
-- Covers native 32-bit IEEE 754 float (REAL / FLOAT4) storage, arithmetic, mixed promotions,
-- pg_typeof, ordered indexes, special values, and aggregates.

-- @skip[non-goal:pg-internal-funcs]: pg_input_is_valid, pg_input_error_info
-- @skip[non-goal:special-float]: negative zero canonicalization (-0.0::real -> 0) and subnormal bit-pattern tests

DROP TABLE IF EXISTS pg_float4_tbl;
CREATE TABLE pg_float4_tbl (id INT PRIMARY KEY, f1 REAL);

INSERT INTO pg_float4_tbl VALUES (1, 0.0);
INSERT INTO pg_float4_tbl VALUES (2, -34.84);
INSERT INTO pg_float4_tbl VALUES (3, -1004.30);
INSERT INTO pg_float4_tbl VALUES (4, 123.5);
INSERT INTO pg_float4_tbl VALUES (5, 1.5);

CREATE INDEX pg_float4_f1_idx ON pg_float4_tbl (f1);

-- Invalid inputs
-- @sqlstate
SELECT CAST('xyz' AS REAL);
-- @sqlstate
SELECT CAST('' AS REAL);

SELECT id, f1 FROM pg_float4_tbl ORDER BY id;
SELECT id, f1 FROM pg_float4_tbl ORDER BY f1, id;

-- Comparisons and ordered index scans
SELECT id, f1 FROM pg_float4_tbl WHERE f1 = 123.5::real ORDER BY id;
SELECT id, f1 FROM pg_float4_tbl WHERE f1 <> 0.0::real ORDER BY id;
SELECT id, f1 FROM pg_float4_tbl WHERE f1 < 0.0::real ORDER BY id;
SELECT id, f1 FROM pg_float4_tbl WHERE f1 <= 1.5::real ORDER BY id;
SELECT id, f1 FROM pg_float4_tbl WHERE f1 > 0.0::real ORDER BY id;
SELECT id, f1 FROM pg_float4_tbl WHERE f1 >= 1.5::real ORDER BY id;

-- Width-preserving float4 arithmetic and mixed promotions
SELECT pg_typeof(f1), pg_typeof(f1 + 1.0::real), pg_typeof(f1 * 2.0::real),
       pg_typeof(f1 + 1), pg_typeof(f1 + 1::bigint), pg_typeof(f1 + 1.0::double precision)
  FROM pg_float4_tbl WHERE id = 1;
SELECT id, f1 + 2.5::real AS plus_val, f1 - 2.5::real AS minus_val,
       f1 * 2.0::real AS mul_val, f1 / 2.0::real AS div_val
  FROM pg_float4_tbl WHERE id IN (1, 4, 5) ORDER BY id;
SELECT id, -f1 AS neg_val, ABS(f1) AS abs_val FROM pg_float4_tbl WHERE id IN (2, 4, 5) ORDER BY id;

-- Division by zero and overflow
-- @sqlstate
SELECT 1.0::real / 0.0::real;
-- @sqlstate
SELECT 3.0e38::real * 2.0::real;

-- IEEE 754 NaN / Infinity total order in float4
SELECT 'NaN'::real = 'NaN'::real, 'NaN'::real > 3.0e38::real,
       'Infinity'::real > 1::real, '-Infinity'::real < (-3.0e38)::real;

-- Aggregates: SUM(real) -> real, AVG(real) -> double precision, MIN/MAX -> real
SELECT COUNT(*), SUM(f1), pg_typeof(SUM(f1)), AVG(f1), pg_typeof(AVG(f1)),
       MIN(f1), pg_typeof(MIN(f1)), MAX(f1), pg_typeof(MAX(f1))
  FROM pg_float4_tbl WHERE id IN (1, 4, 5);

-- Casts
SELECT CAST(1.5::real AS DOUBLE PRECISION), CAST(1.5::double precision AS REAL),
       CAST(12.75::real AS INT), CAST(12.75::real AS SMALLINT);

DROP TABLE pg_float4_tbl;
