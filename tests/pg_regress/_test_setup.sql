-- Adapted shared fixture subset from refs/postgres/src/test/regress/sql/test_setup.sql
-- Included by query-execution pg_regress suites so both row and column layouts get identical
-- freshly populated fixtures (int2_tbl, int4_tbl, int8_tbl, float8_tbl, text_tbl, char_tbl,
-- varchar_tbl, and deterministic onek).

DROP TABLE IF EXISTS onek;
DROP TABLE IF EXISTS varchar_tbl;
DROP TABLE IF EXISTS char_tbl;
DROP TABLE IF EXISTS text_tbl;
DROP TABLE IF EXISTS float8_tbl;
DROP TABLE IF EXISTS int8_tbl;
DROP TABLE IF EXISTS int4_tbl;
DROP TABLE IF EXISTS int2_tbl;

CREATE TABLE int2_tbl (id BIGINT PRIMARY KEY, f1 BIGINT);
INSERT INTO int2_tbl VALUES (1, 0), (2, 1234), (3, -1234), (4, 32767), (5, -32767);

CREATE TABLE int4_tbl (id BIGINT PRIMARY KEY, f1 BIGINT);
INSERT INTO int4_tbl VALUES (1, 0), (2, 123456), (3, -123456), (4, 2147483647), (5, -2147483647);

CREATE TABLE int8_tbl (id BIGINT PRIMARY KEY, q1 BIGINT, q2 BIGINT);
INSERT INTO int8_tbl VALUES
    (1, 123, 456),
    (2, 123, 4567890123456789),
    (3, 4567890123456789, 123),
    (4, 4567890123456789, 4567890123456789),
    (5, 4567890123456789, -4567890123456789);

CREATE TABLE float8_tbl (id BIGINT PRIMARY KEY, f1 DOUBLE PRECISION);
INSERT INTO float8_tbl VALUES (1, 0.0), (2, -34.84), (3, -1004.30), (4, 123.45), (5, 999.5);

CREATE TABLE text_tbl (id BIGINT PRIMARY KEY, f1 TEXT);
INSERT INTO text_tbl VALUES (1, 'doh!'), (2, 'hi de ho neighbor');

CREATE TABLE char_tbl (id BIGINT PRIMARY KEY, f1 TEXT);
INSERT INTO char_tbl VALUES (1, 'a'), (2, 'ab'), (3, 'abcd'), (4, 'abcd    ');

CREATE TABLE varchar_tbl (id BIGINT PRIMARY KEY, f1 TEXT);
INSERT INTO varchar_tbl VALUES (1, 'a'), (2, 'ab'), (3, 'abcd'), (4, 'abcd    ');

-- Deterministic subset of PostgreSQL's `onek` table (32 rows covering two/four/ten/twenty/hundred)
CREATE TABLE onek (
    unique1 BIGINT PRIMARY KEY,
    unique2 BIGINT UNIQUE,
    two BIGINT,
    four BIGINT,
    ten BIGINT,
    twenty BIGINT,
    hundred BIGINT,
    even BIGINT,
    odd BIGINT,
    stringu1 TEXT,
    stringu2 TEXT,
    string4 TEXT
);

INSERT INTO onek VALUES
    (0, 100, 0, 0, 0, 0, 0, 0, 1, 'AAAAAA', 'BAAAAA', 'AAAAxx'),
    (1, 101, 1, 1, 1, 1, 1, 2, 3, 'BAAAAA', 'CAAAAA', 'HHHHxx'),
    (2, 102, 0, 2, 2, 2, 2, 4, 5, 'CAAAAA', 'DAAAAA', 'OOOOxx'),
    (3, 103, 1, 3, 3, 3, 3, 6, 7, 'DAAAAA', 'EAAAAA', 'VVVVxx'),
    (4, 104, 0, 0, 4, 4, 4, 8, 9, 'EAAAAA', 'FAAAAA', 'AAAAxx'),
    (5, 105, 1, 1, 5, 5, 5, 10, 11, 'FAAAAA', 'GAAAAA', 'HHHHxx'),
    (6, 106, 0, 2, 6, 6, 6, 12, 13, 'GAAAAA', 'HAAAAA', 'OOOOxx'),
    (7, 107, 1, 3, 7, 7, 7, 14, 15, 'HAAAAA', 'IAAAAA', 'VVVVxx'),
    (8, 108, 0, 0, 8, 8, 8, 16, 17, 'IAAAAA', 'JAAAAA', 'AAAAxx'),
    (9, 109, 1, 1, 9, 9, 9, 18, 19, 'JAAAAA', 'KAAAAA', 'HHHHxx'),
    (10, 110, 0, 2, 0, 10, 10, 20, 21, 'KAAAAA', 'LAAAAA', 'OOOOxx'),
    (11, 111, 1, 3, 1, 11, 11, 22, 23, 'LAAAAA', 'MAAAAA', 'VVVVxx'),
    (12, 112, 0, 0, 2, 12, 12, 24, 25, 'MAAAAA', 'NAAAAA', 'AAAAxx'),
    (13, 113, 1, 1, 3, 13, 13, 26, 27, 'NAAAAA', 'OAAAAA', 'HHHHxx'),
    (14, 114, 0, 2, 4, 14, 14, 28, 29, 'OAAAAA', 'PAAAAA', 'OOOOxx'),
    (15, 115, 1, 3, 5, 15, 15, 30, 31, 'PAAAAA', 'QAAAAA', 'VVVVxx'),
    (16, 116, 0, 0, 6, 16, 16, 32, 33, 'QAAAAA', 'RAAAAA', 'AAAAxx'),
    (17, 117, 1, 1, 7, 17, 17, 34, 35, 'RAAAAA', 'SAAAAA', 'HHHHxx'),
    (18, 118, 0, 2, 8, 18, 18, 36, 37, 'SAAAAA', 'TAAAAA', 'OOOOxx'),
    (19, 119, 1, 3, 9, 19, 19, 38, 39, 'TAAAAA', 'UAAAAA', 'VVVVxx'),
    (20, 120, 0, 0, 0, 0, 20, 40, 41, 'UAAAAA', 'VAAAAA', 'AAAAxx'),
    (21, 121, 1, 1, 1, 1, 21, 42, 43, 'VAAAAA', 'WAAAAA', 'HHHHxx'),
    (22, 122, 0, 2, 2, 2, 22, 44, 45, 'WAAAAA', 'XAAAAA', 'OOOOxx'),
    (23, 123, 1, 3, 3, 3, 23, 46, 47, 'XAAAAA', 'YAAAAA', 'VVVVxx'),
    (24, 124, 0, 0, 4, 4, 24, 48, 49, 'YAAAAA', 'ZAAAAA', 'AAAAxx'),
    (25, 125, 1, 1, 5, 5, 25, 50, 51, 'ZAAAAA', 'ABAAAA', 'HHHHxx'),
    (26, 126, 0, 2, 6, 6, 26, 52, 53, 'ABAAAA', 'BBAAAA', 'OOOOxx'),
    (27, 127, 1, 3, 7, 7, 27, 54, 55, 'BBAAAA', 'CBAAAA', 'VVVVxx'),
    (28, 128, 0, 0, 8, 8, 28, 56, 57, 'CBAAAA', 'DBAAAA', 'AAAAxx'),
    (29, 129, 1, 1, 9, 9, 29, 58, 59, 'DBAAAA', 'EBAAAA', 'HHHHxx'),
    (30, 130, 0, 2, 0, 10, 30, 60, 61, 'EBAAAA', 'FBAAAA', 'OOOOxx'),
    (31, 131, 1, 3, 1, 11, 31, 62, 63, 'FBAAAA', 'GBAAAA', 'VVVVxx');
