-- Adapted from PostgreSQL pg_regress: refs/postgres/src/test/regress/sql/time.sql
-- Covers TIME literals, precision modifiers, 24:00:00 boundary, casts, arithmetic,
-- EXTRACT, MAKE_TIME, ordering, indexes, and TIME[] arrays.

DROP TABLE IF EXISTS pg_time_tbl;
CREATE TABLE pg_time_tbl (id BIGINT PRIMARY KEY, f1 TIME);

INSERT INTO pg_time_tbl VALUES (1, TIME '00:00:00');
INSERT INTO pg_time_tbl VALUES (2, TIME '00:00:01');
INSERT INTO pg_time_tbl VALUES (3, TIME '11:59:59.999999');
INSERT INTO pg_time_tbl VALUES (4, TIME '12:00:00');
INSERT INTO pg_time_tbl VALUES (5, TIME '15:36:39.123456');
INSERT INTO pg_time_tbl VALUES (6, TIME '23:59:59.999999');
INSERT INTO pg_time_tbl VALUES (7, TIME '24:00:00');
INSERT INTO pg_time_tbl VALUES (8, TIME WITHOUT TIME ZONE '08:15:30');
INSERT INTO pg_time_tbl VALUES (9, NULL);

SELECT id, f1, CAST(f1 AS TEXT) AS txt FROM pg_time_tbl ORDER BY id;

-- Invalid TIME literals
-- @sqlstate
SELECT CAST('24:00:01' AS TIME);
-- @sqlstate
SELECT CAST('25:00:00' AS TIME);
-- @sqlstate
SELECT CAST('12:60:00' AS TIME);
-- @sqlstate
SELECT CAST('abc:def' AS TIME);

-- Comparisons, ORDER BY, indexes, aggregates
CREATE INDEX idx_pg_time_f1 ON pg_time_tbl (f1);
SELECT id, f1 FROM pg_time_tbl WHERE f1 < TIME '12:00:00' ORDER BY id;
SELECT id, f1 FROM pg_time_tbl WHERE f1 >= TIME '15:36:39.123456' ORDER BY id;
SELECT id, f1 FROM pg_time_tbl ORDER BY f1 ASC NULLS LAST, id ASC;
SELECT COUNT(*), COUNT(f1), MIN(f1), MAX(f1) FROM pg_time_tbl;

-- TIME arithmetic (wrapping mod 24h for TIME ± INTERVAL, TIME - TIME -> INTERVAL, DATE + TIME -> TIMESTAMP)
SELECT TIME '23:00:00' + INTERVAL '2 hours',
       TIME '01:00:00' - INTERVAL '2 hours',
       TIME '15:30:00' - TIME '12:15:00',
       TIME '08:00:00' - TIME '12:00:00',
       DATE '2026-06-15' + TIME '14:30:00',
       TIME '14:30:00' + DATE '2026-06-15';

-- Casts: TIMESTAMP -> TIME, TIME -> INTERVAL, INTERVAL -> TIME
SELECT CAST(TIMESTAMP '2026-06-15 14:30:45.125' AS TIME),
       CAST(TIME '02:30:00' AS INTERVAL),
       CAST(INTERVAL '26 hours 15 minutes' AS TIME),
       CAST(INTERVAL '-1 hour' AS TIME);

-- EXTRACT and MAKE_TIME
SELECT EXTRACT(HOUR FROM TIME '15:36:39.5'),
       EXTRACT(MINUTE FROM TIME '15:36:39.5'),
       EXTRACT(SECOND FROM TIME '15:36:39.5'),
       EXTRACT(EPOCH FROM TIME '01:02:03.5'),
       MAKE_TIME(14, 30, 45.25);

-- TIME[] array
SELECT ARRAY[TIME '08:00:00', TIME '17:30:00'];

DROP TABLE pg_time_tbl;
