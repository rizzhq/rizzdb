-- Adapted from PostgreSQL pg_regress: refs/postgres/src/test/regress/sql/date.sql
-- Covers DATE literals, leap years, comparisons, EXTRACT, DATE_TRUNC, casts, and invalid dates.

-- @skip[non-goal:pg-special-datetime]: PG special date strings (infinity, -infinity, today, yesterday, tomorrow, BC dates, Julian/non-ISO DateStyle)

DROP TABLE IF EXISTS pg_date_tbl;
CREATE TABLE pg_date_tbl (id BIGINT PRIMARY KEY, f1 DATE);

INSERT INTO pg_date_tbl VALUES (1, DATE '1957-04-09');
INSERT INTO pg_date_tbl VALUES (2, DATE '1957-06-13');
INSERT INTO pg_date_tbl VALUES (3, DATE '1996-02-28');
INSERT INTO pg_date_tbl VALUES (4, DATE '1996-02-29');
INSERT INTO pg_date_tbl VALUES (5, DATE '1996-03-01');
INSERT INTO pg_date_tbl VALUES (6, DATE '2000-02-29');
INSERT INTO pg_date_tbl VALUES (7, DATE '2024-02-29');
INSERT INTO pg_date_tbl VALUES (8, DATE '1970-01-01');
INSERT INTO pg_date_tbl VALUES (9, DATE '1969-12-31');
INSERT INTO pg_date_tbl VALUES (10, NULL);

-- Invalid calendar dates (non-leap years, out-of-range month/day)
-- @sqlstate
SELECT CAST('1995-02-29' AS DATE);
-- @sqlstate
SELECT CAST('1900-02-29' AS DATE);
-- @sqlstate
SELECT CAST('2023-04-31' AS DATE);
-- @sqlstate
SELECT CAST('2023-13-01' AS DATE);
-- @sqlstate
SELECT CAST('2023-00-10' AS DATE);
-- @sqlstate
SELECT CAST('not-a-date' AS DATE);

SELECT id, f1 FROM pg_date_tbl ORDER BY id;

-- Comparisons and ORDER BY
SELECT id, f1 FROM pg_date_tbl WHERE f1 < DATE '1996-02-29' ORDER BY id;
SELECT id, f1 FROM pg_date_tbl WHERE f1 = DATE '1996-02-29' ORDER BY id;
SELECT id, f1 FROM pg_date_tbl WHERE f1 >= DATE '2000-01-01' ORDER BY id;
SELECT id, f1 FROM pg_date_tbl WHERE f1 BETWEEN DATE '1970-01-01' AND DATE '2000-02-29' ORDER BY id;
SELECT id, f1 FROM pg_date_tbl ORDER BY f1 ASC NULLS LAST, id ASC;
SELECT id, f1 FROM pg_date_tbl ORDER BY f1 DESC NULLS FIRST, id ASC;

-- EXTRACT fields from DATE
SELECT id,
       EXTRACT(YEAR FROM f1) AS yr,
       EXTRACT(MONTH FROM f1) AS mo,
       EXTRACT(DAY FROM f1) AS dy
  FROM pg_date_tbl WHERE f1 IS NOT NULL ORDER BY id;

-- DATE <-> TEXT and DATE -> TIMESTAMP casts
SELECT CAST(DATE '2024-02-29' AS TEXT);
SELECT CAST('2024-02-29' AS DATE);
SELECT CAST(DATE '2024-02-29' AS TIMESTAMP);

-- DATE arithmetic and MAKE_DATE
SELECT DATE '2024-02-28' + 1,
       1 + DATE '2024-02-28',
       DATE '2024-03-01' - 1,
       DATE '2024-03-01' - DATE '2024-02-28',
       DATE '2024-01-31' + INTERVAL '1 month',
       DATE '2024-03-01' - INTERVAL '1 day',
       MAKE_DATE(2024, 2, 29),
       MAKE_DATE(2026, 12, 30);

-- Invalid MAKE_DATE
-- @sqlstate
SELECT MAKE_DATE(2023, 2, 29);

-- Aggregates on DATE
SELECT COUNT(*), COUNT(f1), MIN(f1), MAX(f1) FROM pg_date_tbl;

DROP TABLE pg_date_tbl;
