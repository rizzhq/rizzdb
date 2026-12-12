-- Adapted from PostgreSQL pg_regress: refs/postgres/src/test/regress/sql/boolean.sql
-- Covers boolean literals, PG input syntax, 3VL, IS [NOT] TRUE/FALSE/UNKNOWN, casts, and joins.

-- @skip[non-goal:pg-internal-funcs]: pg_input_is_valid, pg_input_error_info, booleq, boolne
-- @skip[non-goal:pg17-plus-syntax]: IMPLIES operator (not in PostgreSQL 16)

SELECT 1 AS one;

-- Built-in type bool input syntax
SELECT true AS true_val;
SELECT false AS false_val;
SELECT bool 't' AS true_val;
SELECT bool '   f           ' AS false_val;
SELECT bool 'true' AS true_val;
-- @sqlstate
SELECT bool 'test' AS error;
SELECT bool 'false' AS false_val;
-- @sqlstate
SELECT bool 'foo' AS error;
SELECT bool 'y' AS true_val;
SELECT bool 'yes' AS true_val;
-- @sqlstate
SELECT bool 'yeah' AS error;
SELECT bool 'n' AS false_val;
SELECT bool 'no' AS false_val;
-- @sqlstate
SELECT bool 'nay' AS error;
SELECT bool 'on' AS true_val;
SELECT bool 'off' AS false_val;
SELECT bool 'of' AS false_val;
-- @sqlstate
SELECT bool 'o' AS error;
-- @sqlstate
SELECT bool 'on_' AS error;
-- @sqlstate
SELECT bool 'off_' AS error;
SELECT bool '1' AS true_val;
-- @sqlstate
SELECT bool '11' AS error;
SELECT bool '0' AS false_val;
-- @sqlstate
SELECT bool '000' AS error;
-- @sqlstate
SELECT bool '' AS error;

-- Boolean operators and comparisons
SELECT bool 't' OR bool 'f' AS true_val;
SELECT bool 't' AND bool 'f' AS false_val;
SELECT NOT bool 'f' AS true_val;
SELECT bool 't' = bool 'f' AS false_val;
SELECT bool 't' <> bool 'f' AS true_val;
SELECT bool 't' > bool 'f' AS true_val;
SELECT bool 't' >= bool 'f' AS true_val;
SELECT bool 'f' < bool 't' AS true_val;
SELECT bool 'f' <= bool 't' AS true_val;

-- Explicit casts to/from text and int
SELECT 'TrUe'::text::boolean AS true_val, 'fAlse'::text::boolean AS false_val;
SELECT '    true   '::text::boolean AS true_val, '     FALSE'::text::boolean AS false_val;
SELECT true::boolean::text AS true_val, false::boolean::text AS false_val;
-- @sqlstate
SELECT '  tru e '::text::boolean AS invalid;
-- @sqlstate
SELECT ''::text::boolean AS invalid;
SELECT 0::boolean, 1::boolean, 2::boolean;

-- Table-backed boolean tests (run on row and column layouts)
DROP TABLE IF EXISTS pg_booltbl1;
DROP TABLE IF EXISTS pg_booltbl2;
DROP TABLE IF EXISTS pg_booltbl3;
DROP TABLE IF EXISTS pg_booltbl4;

CREATE TABLE pg_booltbl1 (id BIGINT PRIMARY KEY, f1 BOOLEAN);
INSERT INTO pg_booltbl1 (id, f1) VALUES (1, bool 't');
INSERT INTO pg_booltbl1 (id, f1) VALUES (2, bool 'True');
INSERT INTO pg_booltbl1 (id, f1) VALUES (3, bool 'true');

SELECT f1 FROM pg_booltbl1 ORDER BY id;
SELECT f1 FROM pg_booltbl1 WHERE f1 = bool 'true' ORDER BY id;
SELECT f1 FROM pg_booltbl1 WHERE f1 <> bool 'false' ORDER BY id;

INSERT INTO pg_booltbl1 (id, f1) VALUES (4, bool 'f');
SELECT f1 FROM pg_booltbl1 WHERE f1 = bool 'false' ORDER BY id;

CREATE TABLE pg_booltbl2 (id BIGINT PRIMARY KEY, f1 BOOLEAN);
INSERT INTO pg_booltbl2 (id, f1) VALUES (1, bool 'f');
INSERT INTO pg_booltbl2 (id, f1) VALUES (2, bool 'false');
INSERT INTO pg_booltbl2 (id, f1) VALUES (3, bool 'False');
INSERT INTO pg_booltbl2 (id, f1) VALUES (4, bool 'FALSE');
-- @sqlstate
INSERT INTO pg_booltbl2 (id, f1) VALUES (5, bool 'XXX');

SELECT f1 FROM pg_booltbl2 ORDER BY id;

SELECT a.id, a.f1, b.id, b.f1
  FROM pg_booltbl1 a, pg_booltbl2 b
  WHERE b.f1 <> a.f1
  ORDER BY a.id, b.id;

SELECT a.id, a.f1, b.id, b.f1
  FROM pg_booltbl1 a, pg_booltbl2 b
  WHERE b.f1 = a.f1 AND a.f1 = bool 'false'
  ORDER BY a.id, b.id;

SELECT a.id, a.f1, b.id, b.f1
  FROM pg_booltbl1 a, pg_booltbl2 b
  WHERE b.f1 = a.f1 OR a.f1 = bool 'true'
  ORDER BY a.f1, b.f1, a.id, b.id;

-- IS [NOT] TRUE / FALSE
SELECT f1 FROM pg_booltbl1 WHERE f1 IS TRUE ORDER BY id;
SELECT f1 FROM pg_booltbl1 WHERE f1 IS NOT FALSE ORDER BY id;
SELECT f1 FROM pg_booltbl1 WHERE f1 IS FALSE ORDER BY id;
SELECT f1 FROM pg_booltbl1 WHERE f1 IS NOT TRUE ORDER BY id;
SELECT f1 FROM pg_booltbl2 WHERE f1 IS TRUE ORDER BY id;
SELECT f1 FROM pg_booltbl2 WHERE f1 IS NOT FALSE ORDER BY id;
SELECT f1 FROM pg_booltbl2 WHERE f1 IS FALSE ORDER BY id;
SELECT f1 FROM pg_booltbl2 WHERE f1 IS NOT TRUE ORDER BY id;

-- BooleanTest (IS TRUE / IS NOT TRUE / IS FALSE / IS NOT FALSE / IS UNKNOWN / IS NOT UNKNOWN)
CREATE TABLE pg_booltbl3 (d TEXT, b BOOLEAN, o BIGINT PRIMARY KEY);
INSERT INTO pg_booltbl3 (d, b, o) VALUES ('true', true, 1);
INSERT INTO pg_booltbl3 (d, b, o) VALUES ('false', false, 2);
INSERT INTO pg_booltbl3 (d, b, o) VALUES ('null', NULL, 3);

SELECT
    d,
    b IS TRUE AS istrue,
    b IS NOT TRUE AS isnottrue,
    b IS FALSE AS isfalse,
    b IS NOT FALSE AS isnotfalse,
    b IS UNKNOWN AS isunknown,
    b IS NOT UNKNOWN AS isnotunknown
FROM pg_booltbl3 ORDER BY o;

-- 3VL short-circuiting and NULL propagation
CREATE TABLE pg_booltbl4 (id BIGINT PRIMARY KEY, isfalse BOOLEAN, istrue BOOLEAN, isnul BOOLEAN);
INSERT INTO pg_booltbl4 VALUES (1, false, true, NULL);

SELECT istrue AND isnul AND istrue FROM pg_booltbl4;
SELECT istrue AND istrue AND isnul FROM pg_booltbl4;
SELECT isnul AND istrue AND istrue FROM pg_booltbl4;
SELECT isfalse AND isnul AND istrue FROM pg_booltbl4;
SELECT istrue AND isfalse AND isnul FROM pg_booltbl4;
SELECT isnul AND istrue AND isfalse FROM pg_booltbl4;

SELECT isfalse OR isnul OR isfalse FROM pg_booltbl4;
SELECT isfalse OR isfalse OR isnul FROM pg_booltbl4;
SELECT isnul OR isfalse OR isfalse FROM pg_booltbl4;
SELECT isfalse OR isnul OR istrue FROM pg_booltbl4;
SELECT istrue OR isfalse OR isnul FROM pg_booltbl4;
SELECT isnul OR istrue OR isfalse FROM pg_booltbl4;

DROP TABLE pg_booltbl1;
DROP TABLE pg_booltbl2;
DROP TABLE pg_booltbl3;
DROP TABLE pg_booltbl4;
