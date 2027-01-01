-- Wave 1 everyday PostgreSQL scalar, regex, formatting, bitwise,
-- statistical, and ordered-set aggregate built-ins.

-- =============================================================================
-- 1. String, formatting, hashing, and binary encoding built-ins
-- =============================================================================

SELECT split_part('a,b,c,d', ',', 1),
       split_part('a,b,c,d', ',', 3),
       split_part('a,b,c,d', ',', 5),
       split_part('a,b,c,d', ',', -1),
       split_part('a,b,c,d', ',', -2),
       split_part('a,b,c,d', ',', -5),
       split_part('abc', '', 1),
       split_part('abc', '', 2),
       split_part('', ',', 1),
       split_part(NULL, ',', 1),
       split_part('a,b', NULL, 1),
       split_part('a,b', ',', NULL);
-- field 0 must error (22023)
SELECT split_part('a,b', ',', 0);

SELECT lpad('hi', 5),
       lpad('hi', 5, 'xy'),
       lpad('hello', 3, 'xy'),
       lpad('hi', 0, 'xy'),
       lpad('hi', -2, 'xy'),
       lpad('hi', 5, ''),
       rpad('hi', 5),
       rpad('hi', 5, 'xy'),
       rpad('hello', 3, 'xy'),
       rpad('hi', 0, 'xy'),
       rpad('hi', -2, 'xy'),
       rpad('hi', 5, ''),
       lpad('é', 4, 'ü'),
       rpad('é', 4, 'ü');

SELECT initcap('hi THOMAS'),
       initcap('hello-world_123abc'),
       initcap(''),
       translate('12345', '143', 'ax'),
       translate('hello world', 'lo', '1'),
       translate('abc', '', 'xyz'),
       ascii('A'),
       ascii('abc'),
       ascii(''),
       ascii('é'),
       chr(65),
       chr(233),
       chr(128512);
-- chr(0) and negative codepoints must error (22023)
SELECT chr(0);
SELECT chr(-1);

SELECT format('Hello %s', 'world'),
       format('Hello %s, %1$s!', 'world'),
       format('%% %s %I %L', 'a', 'simple', 'it''s'),
       format('%I|%I|%I', 'abc', 'MixedCase', 'select'),
       format('%L|%L', NULL, 'hello'),
       format('|%5s|%-5s|%*s|%-*s|', 'ab', 'ab', 4, 'x', 4, 'x'),
       format('%2$s-%1$s', 'first', 'second'),
       format('no placeholders');
-- format('%I', NULL) must error (22004)
SELECT format('%I', NULL);

SELECT md5(''),
       md5('abc'),
       md5('The quick brown fox jumps over the lazy dog'),
       md5(E'\\x616263'::bytea);

SELECT encode(E'\\x000102ff'::bytea, 'hex'),
       encode(decode('000102ff', 'hex'), 'hex'),
       encode(E'\\x48656c6c6f'::bytea, 'base64'),
       encode(decode('SGVsbG8=', 'base64'), 'hex'),
       encode(repeat('abcdefghij', 8)::bytea, 'base64'),
       encode(decode(encode(repeat('abcdefghij', 8)::bytea, 'base64'), 'base64'), 'hex'),
       encode(E'\\x00415c80ff'::bytea, 'escape'),
       encode(decode(E'\\000A\\\\\\200\\377', 'escape'), 'hex');
-- Invalid format / invalid input must error (22023)
SELECT encode(E'\\x01'::bytea, 'unknown_fmt');
SELECT decode('zz', 'hex');

-- =============================================================================
-- 2. Datetime & numeric formatting / parsing (to_char, to_date, to_timestamp)
-- =============================================================================

SET TIME ZONE 'UTC';

SELECT to_char(DATE '2026-04-05', 'YYYY-MM-DD'),
       to_char(DATE '2026-04-05', 'FMMonth FMDD, YYYY'),
       to_char(DATE '2026-04-05', 'Mon Dy ID DDD Q'),
       to_char(TIMESTAMP '2026-04-05 14:07:09.123456', 'YYYY-MM-DD HH24:MI:SS.MS'),
       to_char(TIMESTAMP '2026-04-05 14:07:09.123456', 'HH12:MI:SS AM'),
       to_char(TIMESTAMP '2026-04-05 00:05:00', 'HH12:MI AM'),
       to_char(TIMESTAMP '2026-04-05 12:00:00', 'HH12:MI PM'),
       to_char(TIMESTAMPTZ '2026-04-05 14:07:09+00', 'YYYY-MM-DD HH24:MI:SS TZ'),
       to_char(INTERVAL '1 year 2 mons 3 days 04:05:06', 'YYYY-MM-DD HH24:MI:SS'),
       to_char(DATE '2026-04-05', '"Date:" YYYY/MM/DD');

SET TIME ZONE 'America/New_York';
SELECT to_char(TIMESTAMPTZ '2026-07-04 18:30:00+00', 'YYYY-MM-DD HH24:MI:SS OF');
SELECT to_timestamp('2026-07-04 14:30:00', 'YYYY-MM-DD HH24:MI:SS');
SET TIME ZONE 'UTC';

SELECT to_date('2026-04-05', 'YYYY-MM-DD'),
       to_date('05 Apr 2026', 'DD Mon YYYY'),
       to_date('20260405', 'YYYYMMDD'),
       to_timestamp(0),
       to_timestamp(1700000000.5),
       to_timestamp('2026-04-05 14:07:09', 'YYYY-MM-DD HH24:MI:SS'),
       to_timestamp('2026-04-05 02:07:09 PM', 'YYYY-MM-DD HH12:MI:SS PM');

SELECT to_char(12345, '999,999'),
       to_char(12345, 'FM999,999'),
       to_char(42, '00000'),
       to_char(42, 'FM00000'),
       to_char(-42, 'S999'),
       to_char(42, 'S999'),
       to_char(-42, '999MI'),
       to_char(-42, '999PR'),
       to_char(1234.5, '9,999.99'),
       to_char(1234.5, 'FM9,999.00'),
       to_char(0.5, 'FM0.99'),
       to_char(0.5, '9.99'),
       to_char(-0.5, '9.99'),
       to_char(0.5, '0.99'),
       to_char(0.0, '9.99'),
       to_char(0.5, 'FM9.99'),
       to_char(-0.5, 'FM9.99'),
       to_char(0.0, 'FM9.99'),
       to_char(123.456, 'FM999.99');

-- =============================================================================
-- 3. Regular expression functions (regexp_replace, regexp_match, regexp_matches)
-- =============================================================================

SELECT regexp_replace('Thomas', '.[mN]a.', 'M'),
       regexp_replace('foobarbaz', 'b..', 'X'),
       regexp_replace('foobarbaz', 'b..', 'X', 'g'),
       regexp_replace('FooBarBaz', 'b..', 'X', 'gi'),
       regexp_replace('123-456-789', '(\d+)-(\d+)', '\2:\1'),
       regexp_replace('abc', 'b', '[\&]'),
       regexp_replace('a1b2c3', '\d', 'X', 1, 2),
       regexp_replace('a1b2c3', '\d', 'X', 3, 0),
       regexp_replace('a1b2c3', '\d', 'X', 3, 1),
       regexp_replace('a1B2c3', '[a-z]', 'Z', 1, 0, 'i'),
       regexp_replace('<b>one</b><b>two</b>', '<b>(.*?)</b>', '[\1]', 'g');
-- Invalid regex flag / pattern
SELECT regexp_replace('abc', 'a', 'b', 'z');
SELECT regexp_replace('abc', '[unclosed', 'b');

SELECT regexp_match('foobarbequebaz', '(bar)(beque)'),
       regexp_match('foobarbequebaz', 'bar'),
       regexp_match('foobar', 'zzz'),
       regexp_match('FooBar', '(bar)', 'i'),
       regexp_match('ab', '(a)(x)?(b)');
-- regexp_match rejects 'g' flag (22023)
SELECT regexp_match('abc', 'a', 'g');

SELECT m FROM regexp_matches('foobarbequebazilbarfbonk', '(b[^b]+)(b[^b]+)', 'g') AS m;
SELECT m, ord FROM regexp_matches('a1b22c333', '([a-z])(\d+)', 'g') WITH ORDINALITY AS t(m, ord);
SELECT m FROM regexp_matches('foobar', 'zzz', 'g') AS m;

CREATE TABLE rx_rows (id INT PRIMARY KEY, body TEXT);
INSERT INTO rx_rows VALUES (1, 'k1=10 k2=20'), (2, 'none'), (3, 'k3=30');
SELECT id, regexp_matches(body, '([a-z]\d)=(\d+)', 'g') AS kv
  FROM rx_rows
 ORDER BY id, kv;

-- =============================================================================
-- 4. Bitwise integer operators (&, |, #, ~, <<, >>) and precedence
-- =============================================================================

SELECT 91 & 15,
       32 | 3,
       17 # 5,
       ~1,
       ~0,
       ~(-1),
       1 << 4,
       8 >> 2,
       (-8) >> 1;

SELECT 91::smallint & 15::smallint,
       32::bigint | 3::bigint,
       17::bigint # 5::bigint,
       ~(1::smallint),
       ~(1::bigint),
       1::bigint << 40,
       (1::bigint << 40) >> 38;

-- Precedence: prefix ~ has lower precedence than + / - (PG %left Op),
-- and bitwise ops bind looser than arithmetic.
SELECT ~1 + 2,
       ~(1 + 2),
       1 & ~2,
       1 & (~2),
       1 << 2 + 1,
       16 >> 1 + 1,
       (1 | 2) & 3,
       1 & NULL,
       ~NULL::int;

SELECT pg_typeof(1::smallint & 2::smallint),
       pg_typeof(1::int & 2::int),
       pg_typeof(1::bigint & 2::bigint),
       pg_typeof(~(1::smallint)),
       pg_typeof(1::bigint << 2);

-- =============================================================================
-- 5. Statistical & ordered-set aggregates
-- =============================================================================

CREATE TABLE stat_t (grp TEXT, v DOUBLE PRECISION, iv INTERVAL, label TEXT);
INSERT INTO stat_t VALUES
  ('a', 10, INTERVAL '1 hour', 'alpha'),
  ('a', 20, INTERVAL '2 hours', 'beta'),
  ('a', 20, INTERVAL '3 hours', 'gamma'),
  ('a', 40, INTERVAL '4 hours', 'delta'),
  ('a', NULL, NULL, NULL),
  ('b', 5, INTERVAL '10 minutes', 'only'),
  ('c', NULL, NULL, NULL);

CREATE TABLE empty_stat_t (v DOUBLE PRECISION);

SELECT grp,
       round(stddev(v)::numeric, 6) AS sd,
       round(stddev_samp(v)::numeric, 6) AS sd_s,
       round(stddev_pop(v)::numeric, 6) AS sd_p,
       round(variance(v)::numeric, 6) AS vr,
       round(var_samp(v)::numeric, 6) AS vr_s,
       round(var_pop(v)::numeric, 6) AS vr_p,
       round(stddev_samp(DISTINCT v)::numeric, 6) AS sd_d,
       round(var_pop(DISTINCT v)::numeric, 6) AS vp_d
  FROM stat_t
 GROUP BY grp
 ORDER BY grp;

SELECT round(stddev(v)::numeric, 6) AS sd_empty,
       round(stddev_pop(v)::numeric, 6) AS sdp_empty,
       round(variance(v)::numeric, 6) AS vr_empty,
       round(var_pop(v)::numeric, 6) AS vrp_empty
  FROM empty_stat_t;

SELECT grp,
       percentile_cont(0.0) WITHIN GROUP (ORDER BY v) AS p0,
       percentile_cont(0.25) WITHIN GROUP (ORDER BY v) AS p25,
       percentile_cont(0.5) WITHIN GROUP (ORDER BY v) AS p50,
       percentile_cont(0.75) WITHIN GROUP (ORDER BY v) AS p75,
       percentile_cont(1.0) WITHIN GROUP (ORDER BY v) AS p100,
       percentile_cont(0.5) WITHIN GROUP (ORDER BY v DESC) AS p50_desc,
       percentile_disc(0.5) WITHIN GROUP (ORDER BY v) AS d50,
       percentile_disc(0.5) WITHIN GROUP (ORDER BY v DESC) AS d50_desc,
       percentile_disc(0.5) WITHIN GROUP (ORDER BY label) AS d_label,
       percentile_cont(0.5) WITHIN GROUP (ORDER BY iv) AS p50_iv
  FROM stat_t
 GROUP BY grp
 ORDER BY grp;

SELECT percentile_cont(ARRAY[0.0, 0.25, 0.5, 0.75, 1.0]) WITHIN GROUP (ORDER BY v) AS pc_arr,
       percentile_disc(ARRAY[0.0, 0.25, 0.5, 0.75, 1.0]) WITHIN GROUP (ORDER BY v) AS pd_arr,
       percentile_cont(ARRAY[0.5, NULL, 1.0]) WITHIN GROUP (ORDER BY v) AS pc_null_elem,
       percentile_disc(ARRAY[]::float8[]) WITHIN GROUP (ORDER BY v) AS pd_empty_arr,
       percentile_cont(NULL) WITHIN GROUP (ORDER BY v) AS pc_null_frac,
       percentile_cont(0.5) WITHIN GROUP (ORDER BY v) FILTER (WHERE grp = 'a' AND v >= 20) AS pc_filt
  FROM stat_t;

-- Empty input with valid fraction returns NULL
SELECT percentile_cont(0.5) WITHIN GROUP (ORDER BY v) AS pc_e,
       percentile_disc(0.5) WITHIN GROUP (ORDER BY v) AS pd_e,
       percentile_cont(ARRAY[0.5]) WITHIN GROUP (ORDER BY v) AS pca_e,
       percentile_disc(ARRAY[0.5]) WITHIN GROUP (ORDER BY v) AS pda_e
  FROM empty_stat_t;

-- Out-of-range fraction must error (22003), even on empty input
SELECT percentile_cont(-0.1) WITHIN GROUP (ORDER BY v) FROM stat_t;
SELECT percentile_cont(1.1) WITHIN GROUP (ORDER BY v) FROM stat_t;
SELECT percentile_disc(1.5) WITHIN GROUP (ORDER BY v) FROM stat_t;
SELECT percentile_cont(2.0) WITHIN GROUP (ORDER BY v) FROM empty_stat_t;
SELECT percentile_cont(ARRAY[0.5, 1.5]) WITHIN GROUP (ORDER BY v) FROM stat_t;
SELECT percentile_cont('NaN'::float8) WITHIN GROUP (ORDER BY v) FROM stat_t;

DROP TABLE rx_rows;
DROP TABLE stat_t;
DROP TABLE empty_stat_t;
