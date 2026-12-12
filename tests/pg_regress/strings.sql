-- Adapted from PostgreSQL pg_regress: refs/postgres/src/test/regress/sql/strings.sql
-- Covers string literals, LIKE/ILIKE, SUBSTRING, TRIM/LTRIM/RTRIM/BTRIM, POSITION/STRPOS,
-- REPLACE, REPEAT, UPPER/LOWER, and UTF-8 / bytea basics.

-- @skip[non-goal:pg-internal-funcs]: encode/decode, md5/sha256, ascii/chr, split_part, translate, overlay, initcap, lpad/rpad, quote_ident
-- @skip[non-goal:pg-escape-string-syntax]: Unicode U&'...' escapes, SIMILAR TO, bit/varbit strings

-- Basic string literals and quote escaping
SELECT 'first line' AS s1;
SELECT 'it''s a ''quoted'' string' AS s2;
SELECT '' AS empty_str;

-- Character and byte lengths (ASCII + UTF-8)
SELECT LENGTH('abcdef'), CHAR_LENGTH('abcdef'), CHARACTER_LENGTH('abcdef'), OCTET_LENGTH('abcdef');
SELECT LENGTH('žluť'), CHAR_LENGTH('žluť'), CHARACTER_LENGTH('žluť'), OCTET_LENGTH('žluť');
SELECT LENGTH(''), OCTET_LENGTH('');
SELECT LENGTH(NULL), OCTET_LENGTH(NULL);

-- UPPER and LOWER
SELECT UPPER('hello World 123'), LOWER('HELLO World 123');
SELECT UPPER(NULL), LOWER(NULL);

-- TRIM, BTRIM, LTRIM, RTRIM
SELECT TRIM('   hello   ');
SELECT TRIM(LEADING 'x' FROM 'xxxhelloxxx');
SELECT TRIM(TRAILING 'x' FROM 'xxxhelloxxx');
SELECT TRIM(BOTH 'x' FROM 'xxxhelloxxx');
SELECT BTRIM('xyxtrimyyx', 'xyz');
SELECT LTRIM('zzzytest', 'xyz');
SELECT RTRIM('testxxzx', 'xyz');
SELECT LTRIM('   abc   '), RTRIM('   abc   '), BTRIM('   abc   ');

-- SUBSTRING / SUBSTR
SELECT SUBSTRING('abcdef' FROM 2 FOR 3);
SELECT SUBSTRING('abcdef' FROM 2);
SELECT SUBSTRING('abcdef' FROM 10 FOR 3);
SELECT SUBSTRING('abcdef', 2, 3);
SELECT SUBSTRING('abcdef', 2);
SELECT SUBSTRING('žluťoučký', 2, 4);

-- POSITION and STRPOS
SELECT POSITION('om' IN 'Thomas');
SELECT POSITION('zz' IN 'Thomas');
SELECT POSITION('' IN 'Thomas');
SELECT STRPOS('high', 'ig');
SELECT STRPOS('high', 'zz');
SELECT STRPOS('high', '');
SELECT STRPOS(NULL, 'a'), STRPOS('a', NULL);

-- REPLACE and REPEAT
SELECT REPLACE('abcdefabcdef', 'cd', 'XX');
SELECT REPLACE('abcdefabcdef', 'cd', '');
SELECT REPLACE('abcdef', 'zz', 'XX');
SELECT REPLACE('abcdef', '', 'XX');
SELECT REPLACE(NULL, 'a', 'b'), REPLACE('a', NULL, 'b'), REPLACE('a', 'b', NULL);
SELECT REPEAT('Pg', 4);
SELECT REPEAT('Pg', 0);
SELECT REPEAT('Pg', -3);
SELECT REPEAT('', 5);
SELECT REPEAT(NULL, 3), REPEAT('Pg', NULL);

-- LIKE and ILIKE edge cases
DROP TABLE IF EXISTS pg_strings_tbl;
CREATE TABLE pg_strings_tbl (id BIGINT PRIMARY KEY, s TEXT);
INSERT INTO pg_strings_tbl VALUES (1, 'hawkeye');
INSERT INTO pg_strings_tbl VALUES (2, 'h%wkeye');
INSERT INTO pg_strings_tbl VALUES (3, 'h_wkeye');
INSERT INTO pg_strings_tbl VALUES (4, 'HAWKEYE');
INSERT INTO pg_strings_tbl VALUES (5, 'indio');
INSERT INTO pg_strings_tbl VALUES (6, 'shadow');
INSERT INTO pg_strings_tbl VALUES (7, '');
INSERT INTO pg_strings_tbl VALUES (8, NULL);

SELECT id, s FROM pg_strings_tbl WHERE s LIKE 'h%' ORDER BY id;
SELECT id, s FROM pg_strings_tbl WHERE s LIKE 'h_wkeye' ORDER BY id;
SELECT id, s FROM pg_strings_tbl WHERE s LIKE '%eye' ORDER BY id;
SELECT id, s FROM pg_strings_tbl WHERE s NOT LIKE 'h%' ORDER BY id;
SELECT id, s FROM pg_strings_tbl WHERE s ILIKE 'h%' ORDER BY id;
SELECT id, s FROM pg_strings_tbl WHERE s ILIKE '%EYE' ORDER BY id;
SELECT id, s FROM pg_strings_tbl WHERE s LIKE 'h\%wkeye' ORDER BY id;
SELECT id, s FROM pg_strings_tbl WHERE s LIKE 'h\_wkeye' ORDER BY id;
SELECT id, s FROM pg_strings_tbl WHERE s LIKE '' ORDER BY id;

-- Table-backed string transformations
SELECT id, UPPER(s), LOWER(s), REPLACE(s, 'e', 'E'), STRPOS(s, 'e')
  FROM pg_strings_tbl ORDER BY id;

DROP TABLE pg_strings_tbl;
