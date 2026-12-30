-- Adapted from PostgreSQL pg_regress: refs/postgres/src/test/regress/sql/interval.sql
-- Covers INTERVAL literals (PG verbose, SQL standard, ISO-8601), field qualifiers, formatting,
-- arithmetic, non-injective equality (1 month = 30 days = 720 hours), ordering, GROUP BY,
-- DISTINCT, UNIQUE/ordered indexes, SUM/AVG, DATE_TRUNC, EXTRACT, DATE_BIN, MAKE_INTERVAL,
-- JUSTIFY_*, and INTERVAL[] arrays.

DROP TABLE IF EXISTS pg_interval_tbl;
CREATE TABLE pg_interval_tbl (id BIGINT PRIMARY KEY, f1 INTERVAL);

INSERT INTO pg_interval_tbl VALUES (1, INTERVAL '1 year 2 mons 3 days 04:05:06');
INSERT INTO pg_interval_tbl VALUES (2, INTERVAL '30 days');
INSERT INTO pg_interval_tbl VALUES (3, INTERVAL '1 month');
INSERT INTO pg_interval_tbl VALUES (4, INTERVAL '720 hours');
INSERT INTO pg_interval_tbl VALUES (5, INTERVAL '-1 year -1 mon -1 day -01:02:03');
INSERT INTO pg_interval_tbl VALUES (6, INTERVAL '1 day -02:00:00');
INSERT INTO pg_interval_tbl VALUES (7, INTERVAL '-1 day 02:00:00');
INSERT INTO pg_interval_tbl VALUES (8, INTERVAL '0');
INSERT INTO pg_interval_tbl VALUES (9, INTERVAL 'P1Y2M3DT4H5M6.5S');
INSERT INTO pg_interval_tbl VALUES (10, NULL);

-- Basic text formatting (exact PG INTSTYLE_POSTGRES parity)
SELECT id, f1, CAST(f1 AS TEXT) AS txt FROM pg_interval_tbl ORDER BY id;

-- SQL field qualifiers and precision modifiers
SELECT INTERVAL '5' DAY,
       INTERVAL '1-2' YEAR TO MONTH,
       INTERVAL '3 04:05:06' DAY TO SECOND,
       INTERVAL '10:20' HOUR TO MINUTE,
       INTERVAL '1 2:3:4' DAY TO MINUTE,
       INTERVAL '2 years 3 months' YEAR,
       INTERVAL '90' DAY;

-- Non-injective equality, ordering, GROUP BY, DISTINCT
SELECT INTERVAL '1 month' = INTERVAL '30 days' AS mon_eq_30d,
       INTERVAL '1 day' = INTERVAL '24 hours' AS day_eq_24h,
       INTERVAL '1 month' < INTERVAL '31 days' AS mon_lt_31d,
       INTERVAL '1 hour' > INTERVAL '59 minutes' AS hr_gt_59m;

SELECT COUNT(*) AS cnt, MIN(id) AS first_id FROM pg_interval_tbl GROUP BY f1 ORDER BY MIN(id);
SELECT COUNT(DISTINCT f1) FROM pg_interval_tbl;
SELECT id, f1 FROM pg_interval_tbl ORDER BY f1 ASC NULLS LAST, id ASC;

-- Interval arithmetic (+, -, unary -, *, /)
SELECT INTERVAL '1 day 2 hours' + INTERVAL '3 hours 30 minutes',
       INTERVAL '1 day' - INTERVAL '6 hours',
       -INTERVAL '2 days 03:04:05',
       INTERVAL '1 day 02:00:00' * 2,
       3 * INTERVAL '15 minutes',
       INTERVAL '1 day' / 2,
       INTERVAL '1 month' * 1.5;

-- Division by zero and invalid inputs
-- @sqlstate
SELECT INTERVAL '1 day' / 0;
-- @sqlstate
SELECT CAST('not-an-interval' AS INTERVAL);

-- Aggregates (COUNT, MIN, MAX, SUM, AVG)
SELECT COUNT(*), COUNT(f1), MIN(f1), MAX(f1), SUM(f1), AVG(f1) FROM pg_interval_tbl;

-- EXTRACT and DATE_TRUNC on INTERVAL
SELECT EXTRACT(YEAR FROM INTERVAL '2 years 3 mons 4 days 05:06:07.5'),
       EXTRACT(MONTH FROM INTERVAL '2 years 3 mons 4 days 05:06:07.5'),
       EXTRACT(DAY FROM INTERVAL '2 years 3 mons 4 days 05:06:07.5'),
       EXTRACT(HOUR FROM INTERVAL '2 years 3 mons 4 days 05:06:07.5'),
       EXTRACT(MINUTE FROM INTERVAL '2 years 3 mons 4 days 05:06:07.5'),
       EXTRACT(SECOND FROM INTERVAL '2 years 3 mons 4 days 05:06:07.5'),
       EXTRACT(EPOCH FROM INTERVAL '1 day 02:30:00');

SELECT DATE_TRUNC('year', INTERVAL '2 years 3 mons 4 days 05:06:07'),
       DATE_TRUNC('month', INTERVAL '2 years 3 mons 4 days 05:06:07'),
       DATE_TRUNC('day', INTERVAL '2 years 3 mons 4 days 05:06:07'),
       DATE_TRUNC('hour', INTERVAL '2 years 3 mons 4 days 05:06:07'),
       DATE_TRUNC('minute', INTERVAL '2 years 3 mons 4 days 05:06:07');

-- JUSTIFY_DAYS, JUSTIFY_HOURS, JUSTIFY_INTERVAL, MAKE_INTERVAL
SELECT JUSTIFY_DAYS(INTERVAL '35 days'),
       JUSTIFY_HOURS(INTERVAL '27 hours'),
       JUSTIFY_INTERVAL(INTERVAL '1 mon -1 hour'),
       MAKE_INTERVAL(1, 2, 1, 3, 4, 5, 6.5),
       MAKE_INTERVAL(days => 5, hours => 2),
       MAKE_INTERVAL();

-- Ordered index on INTERVAL
CREATE INDEX idx_pg_interval_f1 ON pg_interval_tbl (f1);
SELECT id, f1 FROM pg_interval_tbl WHERE f1 = INTERVAL '30 days' ORDER BY id;
SELECT id, f1 FROM pg_interval_tbl WHERE f1 >= INTERVAL '1 day' ORDER BY id;

-- INTERVAL[] arrays and semantic equality
SELECT ARRAY[INTERVAL '1 day', INTERVAL '2 hours'] = ARRAY[INTERVAL '24 hours', INTERVAL '120 minutes'];

DROP TABLE pg_interval_tbl;
