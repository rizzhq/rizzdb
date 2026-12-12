-- Adapted from PostgreSQL pg_regress: refs/postgres/src/test/regress/sql/timestamp.sql
-- Covers TIMESTAMP literals, microseconds, comparisons, EXTRACT, DATE_TRUNC, casts, and aggregates.

-- @skip[non-goal:pg-special-datetime]: PG special timestamps (infinity, -infinity, epoch, now(), BC dates, timezone/AT TIME ZONE)
-- @skip[planned:ISS-bkqg]: INTERVAL arithmetic, generate_series(timestamp, ...), date_bin, to_char

DROP TABLE IF EXISTS pg_timestamp_tbl;
CREATE TABLE pg_timestamp_tbl (id BIGINT PRIMARY KEY, d1 TIMESTAMP);

INSERT INTO pg_timestamp_tbl VALUES (1, TIMESTAMP '1970-01-01 00:00:00');
INSERT INTO pg_timestamp_tbl VALUES (2, TIMESTAMP '1969-12-31 23:59:59');
INSERT INTO pg_timestamp_tbl VALUES (3, TIMESTAMP '1997-01-02 03:04:05');
INSERT INTO pg_timestamp_tbl VALUES (4, TIMESTAMP '1997-02-10 17:32:01.123456');
INSERT INTO pg_timestamp_tbl VALUES (5, TIMESTAMP '2000-02-29 12:00:00.500000');
INSERT INTO pg_timestamp_tbl VALUES (6, TIMESTAMP '2026-12-12 08:30:45');
INSERT INTO pg_timestamp_tbl VALUES (7, NULL);

-- Invalid timestamp strings
-- @sqlstate
SELECT CAST('2023-02-29 12:00:00' AS TIMESTAMP);
-- @sqlstate
SELECT CAST('2023-01-01 25:00:00' AS TIMESTAMP);
-- @sqlstate
SELECT CAST('2023-01-01 12:60:00' AS TIMESTAMP);
-- @sqlstate
SELECT CAST('garbage' AS TIMESTAMP);

SELECT id, d1 FROM pg_timestamp_tbl ORDER BY id;

-- Comparisons and ORDER BY
SELECT id, d1 FROM pg_timestamp_tbl WHERE d1 < TIMESTAMP '1997-01-02 03:04:05' ORDER BY id;
SELECT id, d1 FROM pg_timestamp_tbl WHERE d1 >= TIMESTAMP '1997-02-10 17:32:01.123456' ORDER BY id;
SELECT id, d1 FROM pg_timestamp_tbl ORDER BY d1 ASC NULLS LAST, id ASC;
SELECT id, d1 FROM pg_timestamp_tbl ORDER BY d1 DESC NULLS FIRST, id ASC;

-- EXTRACT components
SELECT id,
       EXTRACT(YEAR FROM d1) AS yr,
       EXTRACT(MONTH FROM d1) AS mo,
       EXTRACT(DAY FROM d1) AS dy,
       EXTRACT(HOUR FROM d1) AS hr,
       EXTRACT(MINUTE FROM d1) AS mi
  FROM pg_timestamp_tbl WHERE d1 IS NOT NULL ORDER BY id;

-- DATE_TRUNC
SELECT id,
       DATE_TRUNC('year', d1) AS t_yr,
       DATE_TRUNC('month', d1) AS t_mo,
       DATE_TRUNC('day', d1) AS t_dy,
       DATE_TRUNC('hour', d1) AS t_hr
  FROM pg_timestamp_tbl WHERE id IN (1, 3, 4, 6) ORDER BY id;

-- Casts between TIMESTAMP, DATE, and TEXT
SELECT CAST(TIMESTAMP '2026-12-12 08:30:45' AS DATE);
SELECT CAST('2026-12-12 08:30:45' AS TIMESTAMP);

-- Aggregates on TIMESTAMP
SELECT COUNT(*), COUNT(d1), MIN(d1), MAX(d1) FROM pg_timestamp_tbl;

DROP TABLE pg_timestamp_tbl;
