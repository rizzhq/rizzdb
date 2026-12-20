-- Adapted from PostgreSQL pg_regress: refs/postgres/src/test/regress/sql/expressions.sql
-- Covers operator precedence, BETWEEN/NOT BETWEEN, IN/NOT IN with NULLs, IS [NOT] DISTINCT FROM,
-- nested expressions, and cast chains.

-- @skip[non-goal:pg-internal-funcs]: CURRENT_CATALOG/CURRENT_ROLE/SESSION_USER/CURRENT_USER
-- @skip[planned:ISS-bkqg]: ARRAY[...] constructors, ANY(ARRAY[...]), row constructors (a, b) = (c, d)

-- Operator precedence & parenthesization
SELECT 1 + 2 * 3, (1 + 2) * 3, -2 * 3 + 4, 10 - 3 - 2;
SELECT 20 / 3, 20 % 3, -20 / 3, -20 % 3;
SELECT NOT true AND false, NOT (true AND false);
SELECT true OR false AND false, (true OR false) AND false;

-- BETWEEN and NOT BETWEEN (including NULLs)
SELECT 5 BETWEEN 1 AND 10, 5 BETWEEN 5 AND 5, 5 BETWEEN 6 AND 10;
SELECT 5 NOT BETWEEN 1 AND 10, 5 NOT BETWEEN 6 AND 10;
SELECT 5 BETWEEN NULL AND 10, 5 BETWEEN 10 AND NULL;
SELECT 5 BETWEEN 6 AND NULL, 5 BETWEEN NULL AND 4;
SELECT NULL BETWEEN 1 AND 10;

-- IN and NOT IN with NULLs (exact SQL 3VL)
SELECT 1 IN (1, 2, 3), 4 IN (1, 2, 3);
SELECT 1 IN (1, NULL), 4 IN (1, NULL), NULL IN (1, 2);
SELECT 1 NOT IN (2, 3), 1 NOT IN (1, NULL), 4 NOT IN (2, NULL), NULL NOT IN (1, 2);

-- IS [NOT] DISTINCT FROM
SELECT 1 IS DISTINCT FROM 1, 1 IS DISTINCT FROM 2;
SELECT 1 IS DISTINCT FROM NULL, NULL IS DISTINCT FROM 1, NULL IS DISTINCT FROM NULL;
SELECT 1 IS NOT DISTINCT FROM 1, 1 IS NOT DISTINCT FROM 2;
SELECT 1 IS NOT DISTINCT FROM NULL, NULL IS NOT DISTINCT FROM 1, NULL IS NOT DISTINCT FROM NULL;

-- PostgreSQL bytea hex and escape literal decoding
SELECT octet_length('\xdead00ff'::bytea), octet_length('a\\b\000c'::bytea);
-- @sqlstate
SELECT '\xzz'::bytea;

-- Nested arithmetic, string, and conditional expressions over table rows
DROP TABLE IF EXISTS pg_expr_tbl;
CREATE TABLE pg_expr_tbl (
    id BIGINT PRIMARY KEY,
    a BIGINT,
    b BIGINT,
    n NUMERIC(10, 2),
    s TEXT,
    flag BOOLEAN
);

INSERT INTO pg_expr_tbl VALUES (1, 10, 3, 12.50, 'alpha', true);
INSERT INTO pg_expr_tbl VALUES (2, -5, 2, 0.00, 'beta', false);
INSERT INTO pg_expr_tbl VALUES (3, 0, NULL, -4.25, '', NULL);
INSERT INTO pg_expr_tbl VALUES (4, NULL, 7, NULL, NULL, true);

SELECT id,
       COALESCE(a, 0) + COALESCE(b, 0) AS ab_sum,
       CASE WHEN b IS NOT NULL AND b <> 0 THEN a / b ELSE NULL END AS safe_div,
       a IS DISTINCT FROM b AS diff_ab,
       (a BETWEEN -5 AND 10) AS in_range,
       UPPER(COALESCE(s, 'missing')) AS up_s
  FROM pg_expr_tbl
  ORDER BY id;

SELECT id
  FROM pg_expr_tbl
  WHERE (a IS NOT NULL AND a >= 0) OR (flag IS TRUE AND s IS NULL)
  ORDER BY id;

SELECT id
  FROM pg_expr_tbl
  WHERE a NOT IN (0, -5)
  ORDER BY id;

SELECT id
  FROM pg_expr_tbl
  WHERE a IS DISTINCT FROM 0 AND flag IS NOT FALSE
  ORDER BY id;

-- Untyped string literals take the other operand's type in comparisons, IN, BETWEEN,
-- IS [NOT] DISTINCT FROM, CASE WHEN, and NULLIF (while typed TEXT stays strict).
SELECT id FROM pg_expr_tbl WHERE id = '1';
SELECT id FROM pg_expr_tbl WHERE '10' = a;
SELECT id FROM pg_expr_tbl WHERE a IN ('10', '-5') ORDER BY id;
SELECT id FROM pg_expr_tbl WHERE a BETWEEN '-5' AND '0' ORDER BY id;
SELECT id FROM pg_expr_tbl WHERE a IS NOT DISTINCT FROM '10';
SELECT id FROM pg_expr_tbl WHERE n = '12.50' AND n <> '12.501' AND n < '12.501';
SELECT id FROM pg_expr_tbl WHERE flag = 'true' ORDER BY id;
SELECT CASE a WHEN '10' THEN 'ten' ELSE 'other' END FROM pg_expr_tbl ORDER BY id;
SELECT NULLIF(10, '10'), NULLIF(10, '11');
SELECT id FROM pg_expr_tbl WHERE '10' IN (SELECT a FROM pg_expr_tbl) ORDER BY id;
SELECT '10' = '10', '5' BETWEEN 1 AND 10, '10' IN (5, 10);
-- @sqlstate
SELECT id FROM pg_expr_tbl WHERE a = 'not_a_number';
-- @sqlstate
SELECT id FROM pg_expr_tbl WHERE false AND a = 'not_a_number';
-- @sqlstate
SELECT id FROM pg_expr_tbl WHERE a = s;
-- @sqlstate
SELECT id FROM pg_expr_tbl WHERE a = '10'::text;

-- PostgreSQL 16+ radix integer literals, underscore digit separators, and E'...' escape strings
SELECT 0x10, 0XFF, 0x1_000, 0o77, 0O1_0, 0b1010, 0B1111_0000, 1_000_000, 1_000.50_0, 1_0e1_0;
SELECT pg_typeof(0x10), pg_typeof(0x1_0000_0000);
SELECT E'a\nb\tc\rd\\e\'f\b\f\x41\101\u0042\U00000043', e'hello\nworld', E'it''s';
-- @sqlstate
SELECT 0x;
-- @sqlstate
SELECT 0b102;
-- @sqlstate
SELECT 1__0;

DROP TABLE pg_expr_tbl;
