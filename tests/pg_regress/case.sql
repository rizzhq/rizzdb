-- Adapted from PostgreSQL pg_regress: refs/postgres/src/test/regress/sql/case.sql
-- Covers simple CASE, searched CASE, NULL branches, COALESCE, NULLIF, GREATEST, LEAST, and UPDATE CASE.

-- @skip[non-goal:domain]: domain types and composite row expressions in CASE
-- @skip[non-goal:plpgsql]: PL/pgSQL functions inside CASE branches

-- Constant CASE expressions
SELECT '3' AS one, CASE WHEN 1 < 2 THEN 3 END AS simple;
SELECT '<NULL>' AS one, CASE WHEN 1 > 2 THEN 3 END AS simple;
SELECT '3' AS one, CASE WHEN 1 < 2 THEN 3 ELSE 4 END AS simple;
SELECT '4' AS one, CASE WHEN 1 > 2 THEN 3 ELSE 4 END AS simple;
SELECT '6' AS one, CASE WHEN 1 > 2 THEN 3 WHEN 4 < 5 THEN 6 ELSE 7 END AS two_when;

-- Short-circuit evaluation (untaken division-by-zero branch must not error)
SELECT CASE WHEN 1 = 1 THEN 10 ELSE 1 / 0 END;
SELECT CASE WHEN 1 = 2 THEN 1 / 0 ELSE 20 END;
SELECT CASE 1 WHEN 1 THEN 'ok' WHEN 2 THEN CAST(1 / 0 AS TEXT) END;

-- Simple CASE with NULL operand (NULL = NULL is UNKNOWN, must fall through to ELSE)
SELECT CASE NULL WHEN NULL THEN 'matched' ELSE 'not_matched' END;
SELECT CASE 1 WHEN NULL THEN 'null' WHEN 1 THEN 'one' ELSE 'other' END;

-- COALESCE and NULLIF
SELECT COALESCE(NULL, NULL, 3, 4);
SELECT COALESCE(NULL, NULL);
SELECT COALESCE('first', 'second');
SELECT NULLIF(1, 1), NULLIF(1, 2), NULLIF(NULL, 1), NULLIF(1, NULL);
SELECT NULLIF('abc', 'abc'), NULLIF('abc', 'def');

-- GREATEST and LEAST (PostgreSQL ignores NULLs unless all args are NULL)
SELECT GREATEST(1, 5, 3), LEAST(1, 5, 3);
SELECT GREATEST(1, NULL, 5), LEAST(1, NULL, 5);
SELECT GREATEST(NULL, NULL), LEAST(NULL, NULL);
SELECT GREATEST('apple', 'pear', 'banana'), LEAST('apple', 'pear', 'banana');

-- Table-backed CASE, joins, aggregates, and UPDATE
DROP TABLE IF EXISTS pg_case_tbl;
DROP TABLE IF EXISTS pg_case2_tbl;
CREATE TABLE pg_case_tbl (id BIGINT PRIMARY KEY, i BIGINT, f DOUBLE PRECISION);
CREATE TABLE pg_case2_tbl (id BIGINT PRIMARY KEY, i BIGINT, j BIGINT);

INSERT INTO pg_case_tbl VALUES (1, 1, 10.1);
INSERT INTO pg_case_tbl VALUES (2, 2, 20.2);
INSERT INTO pg_case_tbl VALUES (3, 3, -30.3);
INSERT INTO pg_case_tbl VALUES (4, 4, NULL);

INSERT INTO pg_case2_tbl VALUES (1, 1, -1);
INSERT INTO pg_case2_tbl VALUES (2, 2, -2);
INSERT INTO pg_case2_tbl VALUES (3, 3, -3);
INSERT INTO pg_case2_tbl VALUES (4, 2, -4);
INSERT INTO pg_case2_tbl VALUES (5, 1, NULL);
INSERT INTO pg_case2_tbl VALUES (6, NULL, -6);

SELECT id,
  CASE WHEN f > 10.1 THEN 'high'
       WHEN f < 0.0 THEN 'neg'
       WHEN f IS NULL THEN 'null'
       ELSE 'base'
  END AS label
FROM pg_case_tbl ORDER BY id;

SELECT id,
  CASE i WHEN 1 THEN 'one'
         WHEN 2 THEN 'two'
         ELSE 'other'
  END AS word
FROM pg_case_tbl ORDER BY id;

SELECT a.id, b.id,
       COALESCE(a.f, CAST(b.i AS DOUBLE PRECISION), 0.0) AS val
  FROM pg_case_tbl a, pg_case2_tbl b
  WHERE a.i = b.i
  ORDER BY a.id, b.id;

SELECT SUM(CASE WHEN i >= 2 THEN i ELSE 0 END) AS sum_ge2,
       COUNT(CASE WHEN f IS NOT NULL THEN 1 END) AS non_null_f
  FROM pg_case_tbl;

-- CASE in UPDATE
UPDATE pg_case_tbl
  SET i = CASE WHEN i >= 3 THEN (-i) ELSE (2 * i) END;
SELECT id, i, f FROM pg_case_tbl ORDER BY id;

-- CASE output column naming (PostgreSQL FigureColname: strong name from ELSE, else "case")
SELECT id, CASE WHEN id = 1 THEN 10 ELSE id END FROM pg_case_tbl ORDER BY id;
SELECT id, CASE WHEN id = 1 THEN 10 ELSE id END FROM pg_case_tbl ORDER BY 1;
SELECT CASE WHEN id = 1 THEN 100 ELSE id END FROM pg_case_tbl ORDER BY id DESC;

DROP TABLE pg_case2_tbl;
DROP TABLE pg_case_tbl;
