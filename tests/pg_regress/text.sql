-- Adapted from PostgreSQL pg_regress: refs/postgres/src/test/regress/sql/text.sql
-- Covers text comparisons, concatenation, CONCAT/CONCAT_WS, REVERSE, LEFT, RIGHT, and length checks.

-- @skip[planned:ISS-bkqg]: VARIADIC ARRAY[...] arguments, generate_series, array_agg
-- @skip[non-goal:pg-format-funcs]: format(), quote_literal(), to_date()

SELECT text 'this is a text string' = text 'this is a text string' AS is_eq;
SELECT text 'this is a text string' = text 'this is a text strin' AS is_neq;

DROP TABLE IF EXISTS pg_text_tbl;
CREATE TABLE pg_text_tbl (id BIGINT PRIMARY KEY, f1 TEXT);
INSERT INTO pg_text_tbl VALUES (1, 'doh!');
INSERT INTO pg_text_tbl VALUES (2, 'hi de ho neighbor');
INSERT INTO pg_text_tbl VALUES (3, '');
INSERT INTO pg_text_tbl VALUES (4, NULL);

SELECT id, f1 FROM pg_text_tbl ORDER BY id;

-- Implicit cast from integer to text is disallowed in length()
SELECT LENGTH(42);

-- String concatenation with ||
SELECT 'hello' || ' ' || 'world';
SELECT 'hello' || NULL;
SELECT '' || '';

-- CONCAT and CONCAT_WS
SELECT CONCAT('one');
SELECT CONCAT('a', 'b', NULL, 'c');
SELECT CONCAT(1, 2, 3, 'hello', true, false);
SELECT CONCAT_WS('#', 'one');
SELECT CONCAT_WS('#', 1, 2, 3, 'hello', true, false);
SELECT CONCAT_WS(',', 10, 20, NULL, 30);
SELECT CONCAT_WS('', 10, 20, NULL, 30);
SELECT CONCAT_WS(NULL, 10, 20, NULL, 30) IS NULL;

-- REVERSE
SELECT REVERSE('abcde');
SELECT REVERSE('');
SELECT REVERSE(NULL);
SELECT REVERSE('žluťoučký');

-- LEFT and RIGHT (positive, zero, negative, and out-of-range lengths)
SELECT LEFT('ahoj', 0), LEFT('ahoj', 2), LEFT('ahoj', 4), LEFT('ahoj', 10);
SELECT LEFT('ahoj', -1), LEFT('ahoj', -2), LEFT('ahoj', -4), LEFT('ahoj', -10);
SELECT RIGHT('ahoj', 0), RIGHT('ahoj', 2), RIGHT('ahoj', 4), RIGHT('ahoj', 10);
SELECT RIGHT('ahoj', -1), RIGHT('ahoj', -2), RIGHT('ahoj', -4), RIGHT('ahoj', -10);
SELECT LEFT('ahoj', -2147483648), RIGHT('ahoj', -2147483648);
SELECT LEFT(NULL, 2), LEFT('ahoj', NULL), RIGHT(NULL, 2), RIGHT('ahoj', NULL);

-- Table-backed text ops
SELECT id, LENGTH(f1), CHAR_LENGTH(f1), CHARACTER_LENGTH(f1), OCTET_LENGTH(f1), REVERSE(f1)
  FROM pg_text_tbl ORDER BY id;

DROP TABLE pg_text_tbl;
