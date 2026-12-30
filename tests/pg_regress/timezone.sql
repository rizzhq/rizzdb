-- Session TimeZone, IANA TZDB, DST transitions, AT TIME ZONE, DATE_TRUNC, EXTRACT,
-- TIMESTAMPTZ arithmetic, and transactional SET LOCAL TIME ZONE (differential against PG 19).

DROP TABLE IF EXISTS tz_events;

CREATE TABLE tz_events (
    id INT PRIMARY KEY,
    ts TIMESTAMPTZ NOT NULL,
    arr TIMESTAMPTZ[]
);

-- Basic SET TIME ZONE / SHOW TIME ZONE / current_setting / pg_settings
SET TIME ZONE 'UTC';
SHOW TIME ZONE;
SELECT current_setting('timezone');
SELECT setting FROM pg_catalog.pg_settings WHERE name = 'TimeZone';

SET TIME ZONE 'Europe/Prague';
SHOW TIME ZONE;
SELECT current_setting('timezone');
SELECT setting FROM pg_catalog.pg_settings WHERE name = 'TimeZone';

-- Text I/O formatting in winter (CET +01) vs summer (CEST +02)
SELECT
    TIMESTAMPTZ '2026-01-15 12:00:00+00' AS winter_prague,
    TIMESTAMPTZ '2026-07-15 12:00:00+00' AS summer_prague,
    '2026-01-15 13:00:00'::timestamptz AS implicit_winter,
    '2026-07-15 14:00:00'::timestamptz AS implicit_summer,
    '2026-01-15 13:00:00'::timestamptz = TIMESTAMPTZ '2026-01-15 12:00:00+00' AS winter_eq,
    '2026-07-15 14:00:00'::timestamptz = TIMESTAMPTZ '2026-07-15 12:00:00+00' AS summer_eq;

-- Sub-hour offsets: Asia/Kolkata (+05:30) and Pacific/Chatham (+12:45 / +13:45)
SET TIME ZONE 'Asia/Kolkata';
SHOW TIME ZONE;
SELECT TIMESTAMPTZ '2026-06-15 00:00:00+00' AS kolkata_ts;

SET TIME ZONE 'Pacific/Chatham';
SHOW TIME ZONE;
SELECT
    TIMESTAMPTZ '2026-01-15 00:00:00+00' AS chatham_summer,
    TIMESTAMPTZ '2026-07-15 00:00:00+00' AS chatham_winter;

-- POSIX sign convention (Etc/GMT+5 is UTC-5) vs ISO numeric / INTERVAL offsets
SET TIME ZONE 'Etc/GMT+5';
SHOW TIME ZONE;
SELECT TIMESTAMPTZ '2026-06-15 12:00:00+00' AS etc_gmt_plus_5;

SET TIME ZONE -5;
SELECT TIMESTAMPTZ '2026-06-15 12:00:00+00' AS num_minus_5;

SET TIME ZONE 5.5;
SELECT TIMESTAMPTZ '2026-06-15 12:00:00+00' AS num_plus_5_5;

SET TIME ZONE INTERVAL '+02:00';
SELECT TIMESTAMPTZ '2026-06-15 12:00:00+00' AS iv_plus_2;

SET TIME ZONE INTERVAL '-03:30';
SELECT TIMESTAMPTZ '2026-06-15 12:00:00+00' AS iv_minus_3_30;

SET TIME ZONE 'EST5EDT';
SELECT
    TIMESTAMPTZ '2026-01-15 12:00:00+00' AS est_winter,
    TIMESTAMPTZ '2026-07-15 12:00:00+00' AS edt_summer;

-- Transactional SET LOCAL TIME ZONE + SAVEPOINT + ROLLBACK
SET TIME ZONE 'Europe/Prague';
BEGIN;
SET LOCAL TIME ZONE 'America/New_York';
SELECT current_setting('timezone') AS in_tx;
SAVEPOINT sp1;
SET LOCAL TIME ZONE 'Asia/Tokyo';
SELECT current_setting('timezone') AS in_sp;
ROLLBACK TO SAVEPOINT sp1;
SELECT current_setting('timezone') AS after_sp_rollback;
COMMIT;
SELECT current_setting('timezone') AS after_commit;

BEGIN;
SET TIME ZONE 'America/Los_Angeles';
SELECT current_setting('timezone') AS before_abort;
ROLLBACK;
SELECT current_setting('timezone') AS after_abort;

-- TIMESTAMP <-> TIMESTAMPTZ and DATE <-> TIMESTAMPTZ casts (DST transitions)
SET TIME ZONE 'America/New_York';
SELECT
    TIMESTAMP '2026-01-15 10:00:00'::timestamptz AS ny_winter,
    TIMESTAMP '2026-07-15 10:00:00'::timestamptz AS ny_summer,
    TIMESTAMPTZ '2026-01-15 15:00:00+00'::timestamp AS ny_to_ts_winter,
    TIMESTAMPTZ '2026-07-15 14:00:00+00'::timestamp AS ny_to_ts_summer,
    DATE '2026-03-08'::timestamptz AS ny_dst_date,
    TIMESTAMPTZ '2026-07-15 03:30:00+00'::date AS ny_prev_day_date,
    TIMESTAMPTZ '2026-07-15 04:30:00+00'::date AS ny_same_day_date;

-- Spring-forward gap (2026-03-08 02:30 doesn't exist in America/New_York)
-- and fall-back fold (2026-11-01 01:30 occurs twice in America/New_York; PG picks standard time)
SELECT
    '2026-03-08 02:30:00'::timestamptz AS ny_spring_gap,
    '2026-11-01 01:30:00'::timestamptz AS ny_fall_fold;

-- AT TIME ZONE both directions, chained, interval offset, and operator precedence
SELECT
    pg_typeof(TIMESTAMPTZ '2026-06-15 12:00:00+00' AT TIME ZONE 'Europe/Prague') AS t_ts,
    pg_typeof(TIMESTAMP '2026-06-15 14:00:00' AT TIME ZONE 'Europe/Prague') AS t_tstz,
    TIMESTAMPTZ '2026-06-15 12:00:00+00' AT TIME ZONE 'Europe/Prague' AS utc_to_prague_local,
    TIMESTAMP '2026-06-15 14:00:00' AT TIME ZONE 'Europe/Prague' AS prague_local_to_tstz,
    (TIMESTAMPTZ '2026-06-15 12:00:00+00' AT TIME ZONE 'UTC') AT TIME ZONE 'Asia/Tokyo' AS chained_tz,
    TIMESTAMPTZ '2026-06-15 12:00:00+00' AT TIME ZONE INTERVAL '+02:00' AS at_interval_tz,
    TIMESTAMP '2026-06-15 14:00:00' AT TIME ZONE INTERVAL '+02:00' AS ts_at_interval_tz,
    TIMESTAMPTZ '2026-06-15 12:00:00+00' AT TIME ZONE 'UTC' + INTERVAL '1 hour' AS prec_plus;

-- DATE_TRUNC: 2-arg uses session TZ, 3-arg overrides TZ, sub-day preserves fold offset
SET TIME ZONE 'America/New_York';
SELECT
    date_trunc('day', TIMESTAMPTZ '2026-07-15 03:30:00+00') AS ny_day_trunc,
    date_trunc('day', TIMESTAMPTZ '2026-07-15 03:30:00+00', 'UTC') AS utc_day_trunc,
    date_trunc('day', TIMESTAMPTZ '2026-07-15 03:30:00+00', 'Europe/Prague') AS prague_day_trunc,
    date_trunc('month', TIMESTAMPTZ '2026-04-01 02:00:00+00') AS ny_month_trunc,
    date_trunc('hour', TIMESTAMPTZ '2026-11-01 05:30:00+00') AS fold_first_hour,
    date_trunc('hour', TIMESTAMPTZ '2026-11-01 06:30:00+00') AS fold_second_hour,
    date_trunc('day', TIMESTAMPTZ '2026-11-01 05:30:00+00') AS fold_first_day,
    date_trunc('day', TIMESTAMPTZ '2026-11-01 06:30:00+00') AS fold_second_day;

-- EXTRACT / DATE_PART in session TZ
SET TIME ZONE 'Europe/Prague';
SELECT
    extract(hour FROM TIMESTAMPTZ '2026-01-15 12:30:45+00') AS h_winter,
    extract(hour FROM TIMESTAMPTZ '2026-07-15 12:30:45+00') AS h_summer,
    extract(timezone FROM TIMESTAMPTZ '2026-01-15 12:30:45+00') AS tz_winter,
    extract(timezone FROM TIMESTAMPTZ '2026-07-15 12:30:45+00') AS tz_summer,
    extract(timezone_hour FROM TIMESTAMPTZ '2026-07-15 12:30:45+00') AS tzh_summer,
    extract(timezone_minute FROM TIMESTAMPTZ '2026-07-15 12:30:45+00') AS tzm_summer,
    extract(epoch FROM TIMESTAMPTZ '2026-01-15 12:30:45+00') AS ep_winter;

SET TIME ZONE 'Asia/Kolkata';
SELECT
    extract(timezone FROM TIMESTAMPTZ '2026-06-15 00:00:00+00') AS tz_kolkata,
    extract(timezone_hour FROM TIMESTAMPTZ '2026-06-15 00:00:00+00') AS tzh_kolkata,
    extract(timezone_minute FROM TIMESTAMPTZ '2026-06-15 00:00:00+00') AS tzm_kolkata;

-- DST-aware TIMESTAMPTZ + INTERVAL: 1 day vs 24 hours across spring-forward and fall-back
SET TIME ZONE 'America/New_York';
SELECT
    TIMESTAMPTZ '2026-03-08 00:00:00-05' + INTERVAL '1 day' AS spring_plus_1d,
    TIMESTAMPTZ '2026-03-08 00:00:00-05' + INTERVAL '24 hours' AS spring_plus_24h,
    (TIMESTAMPTZ '2026-03-08 00:00:00-05' + INTERVAL '1 day') - TIMESTAMPTZ '2026-03-08 00:00:00-05' AS spring_diff_1d,
    TIMESTAMPTZ '2026-11-01 00:00:00-04' + INTERVAL '1 day' AS fall_plus_1d,
    TIMESTAMPTZ '2026-11-01 00:00:00-04' + INTERVAL '24 hours' AS fall_plus_24h,
    (TIMESTAMPTZ '2026-11-01 00:00:00-04' + INTERVAL '1 day') - TIMESTAMPTZ '2026-11-01 00:00:00-04' AS fall_diff_1d;

-- Table DML & untyped literals respect active session TimeZone across changes
SET TIME ZONE 'Europe/Prague';
INSERT INTO tz_events (id, ts, arr) VALUES
    (1, '2026-01-15 13:00:00', ARRAY['2026-01-15 13:00:00'::timestamptz]),
    (2, '2026-07-15 14:00:00', ARRAY['2026-07-15 14:00:00'::timestamptz]);

SET TIME ZONE 'America/New_York';
INSERT INTO tz_events (id, ts, arr) VALUES
    (3, '2026-01-15 07:00:00', ARRAY['2026-01-15 07:00:00'::timestamptz]);

SELECT id, ts, arr FROM tz_events ORDER BY id;
SELECT id FROM tz_events WHERE ts = '2026-01-15 07:00:00' ORDER BY id;

UPDATE tz_events SET ts = '2026-07-15 08:00:00' WHERE id = 3;
SET TIME ZONE 'UTC';
SELECT id, ts, arr FROM tz_events ORDER BY id;

-- generate_series across DST spring-forward in America/New_York
SET TIME ZONE 'America/New_York';
SELECT gs
  FROM generate_series(
      TIMESTAMPTZ '2026-03-07 12:00:00-05',
      TIMESTAMPTZ '2026-03-09 12:00:00-04',
      INTERVAL '1 day'
  ) AS gs
  ORDER BY gs;

-- Future year (POSIX TZ string extrapolation beyond last explicit transition)
SET TIME ZONE 'Europe/Prague';
SELECT
    TIMESTAMPTZ '2090-01-15 12:00:00+00' AS future_winter,
    TIMESTAMPTZ '2090-07-15 12:00:00+00' AS future_summer;

-- Invalid TimeZone errors -> 22023
-- @sqlstate
SET TIME ZONE 'Mars/Olympus_Mons';
-- @sqlstate
SELECT TIMESTAMPTZ '2026-01-15 12:00:00+00' AT TIME ZONE 'Not/A_Real_Zone';
-- @sqlstate
SELECT date_trunc('day', TIMESTAMPTZ '2026-01-15 12:00:00+00', 'Not/A_Real_Zone');

-- Restore default UTC and clean up
SET TIME ZONE DEFAULT;
SELECT TIMESTAMPTZ '2026-06-15 12:00:00+00' AS default_tz_ts;
SET TIME ZONE 'UTC';
SHOW TIME ZONE;
DROP TABLE tz_events;
