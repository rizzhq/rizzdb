-- Partial and expression ordered indexes (PostgreSQL 19 differential suite).
-- Covers CREATE [UNIQUE] INDEX with WHERE predicates, expression keys, USING btree,
-- predicate-first evaluation, uniqueness transitions, ON CONFLICT (expr) [WHERE pred],
-- 42P17 immutability rejection, 42P10 ON CONFLICT mismatch, 42804 non-bool WHERE,
-- pg_index / pg_constraint / information_schema reflection, FK exclusion,
-- ALTER TABLE RENAME / DROP CASCADE / ALTER COLUMN TYPE, and TRUNCATE.

DROP TABLE IF EXISTS pei_child;
DROP TABLE IF EXISTS pei_users;
DROP TABLE IF EXISTS pei_nums;
DROP TABLE IF EXISTS pei_inv;
DROP TABLE IF EXISTS pei_imm;
DROP TYPE IF EXISTS pei_mood;
DROP SEQUENCE IF EXISTS pei_seq;

-- 1. Partial unique index: soft-delete uniqueness & predicate transitions
CREATE TABLE pei_users (
    id INT PRIMARY KEY,
    email TEXT NOT NULL,
    deleted_at INT
);
INSERT INTO pei_users VALUES
    (1, 'alice@ex.com', NULL),
    (2, 'alice@ex.com', 100),
    (3, 'alice@ex.com', 200),
    (4, 'bob@ex.com', NULL);

CREATE UNIQUE INDEX pei_users_active_email ON pei_users (email) WHERE deleted_at IS NULL;

-- Duplicate active email fails with 23505
-- @sqlstate
INSERT INTO pei_users VALUES (5, 'alice@ex.com', NULL);

-- Duplicate soft-deleted email succeeds
INSERT INTO pei_users VALUES (5, 'alice@ex.com', 300);

-- Soft-delete transitions TRUE -> FALSE, freeing uniqueness
UPDATE pei_users SET deleted_at = 400 WHERE id = 1;
INSERT INTO pei_users VALUES (6, 'alice@ex.com', NULL);

-- Restoring row 1 (FALSE -> TRUE) fails with 23505
-- @sqlstate
UPDATE pei_users SET deleted_at = NULL WHERE id = 1;

SELECT id, email, deleted_at FROM pei_users WHERE deleted_at IS NULL ORDER BY id;
SELECT COUNT(*) FROM pei_users;

-- 2. Predicate-first evaluation: excluded rows skip dangerous key expression
CREATE TABLE pei_inv (id INT PRIMARY KEY, x INT);
INSERT INTO pei_inv VALUES (1, 0), (2, NULL), (3, 5), (4, 10);
CREATE INDEX pei_inv_pos ON pei_inv ((100 / x)) WHERE x > 0;
INSERT INTO pei_inv VALUES (5, 0), (6, 20);
SELECT id FROM pei_inv WHERE x > 0 AND (100 / x) = 20 ORDER BY id;
SELECT id FROM pei_inv WHERE x > 0 AND (100 / x) >= 10 ORDER BY id;

-- 3. Expression indexes: lower(email), arithmetic, DESC, (col) normalization, NULLs
CREATE TABLE pei_nums (id INT PRIMARY KEY, email TEXT, a INT, b INT, active BOOL);
INSERT INTO pei_nums VALUES
    (1, 'Alice@Ex.COM', 1, 10, true),
    (2, 'Bob@Ex.COM', 2, 20, false),
    (3, NULL, 3, 30, true),
    (4, NULL, NULL, 5, false);

CREATE UNIQUE INDEX pei_nums_lower_email ON pei_nums USING btree (lower(email));
CREATE INDEX pei_nums_sum_desc ON pei_nums ((a + b) DESC);
CREATE INDEX pei_nums_norm_a ON pei_nums ((a));
CREATE INDEX pei_nums_active_a ON pei_nums (a) WHERE active = true;

-- Case-insensitive collision fails with 23505
-- @sqlstate
INSERT INTO pei_nums VALUES (5, 'alice@ex.com', 5, 5, true);

-- Querying expression & partial indexes + 3VL soundness
SELECT id FROM pei_nums WHERE lower(email) = 'bob@ex.com';
SELECT id FROM pei_nums WHERE (a + b) = 33;
SELECT id FROM pei_nums ORDER BY (a + b) DESC NULLS LAST, id LIMIT 2;
SELECT id FROM pei_nums ORDER BY (a + b) DESC, id LIMIT 2;
SELECT id FROM pei_nums WHERE active ORDER BY a;
SELECT MIN(a), MAX(a) FROM pei_nums;

-- 4. ON CONFLICT with partial & expression unique indexes
DROP INDEX pei_nums_lower_email;
CREATE UNIQUE INDEX pei_nums_active_lower_email ON pei_nums (lower(email)) WHERE active = true;

-- Missing WHERE clause for partial unique index fails with 42P10
-- @sqlstate
INSERT INTO pei_nums VALUES (10, 'ALICE@EX.COM', 9, 9, true)
    ON CONFLICT (lower(email)) DO UPDATE SET a = EXCLUDED.a;

-- Matching expression + implied WHERE updates row 1
INSERT INTO pei_nums VALUES (10, 'ALICE@EX.COM', 99, 1, true)
    ON CONFLICT (lower(email)) WHERE active DO UPDATE SET a = EXCLUDED.a;
SELECT id, a, active FROM pei_nums WHERE id = 1;

-- Inactive row with same email does not conflict with partial unique index
INSERT INTO pei_nums VALUES (10, 'alice@ex.com', 7, 7, false)
    ON CONFLICT (lower(email)) WHERE active DO UPDATE SET a = 888;
SELECT id, a, active FROM pei_nums WHERE id = 10;

-- Untargeted ON CONFLICT DO NOTHING enforces partial expression unique index
INSERT INTO pei_nums VALUES (11, 'ALICE@EX.COM', 1, 1, true) ON CONFLICT DO NOTHING;
SELECT COUNT(*) FROM pei_nums WHERE id = 11;

-- 5. Immutability (42P17) & non-boolean predicate (42804)
CREATE TYPE pei_mood AS ENUM ('happy', 'sad');
CREATE SEQUENCE pei_seq;
CREATE TABLE pei_imm (
    id INT PRIMARY KEY,
    a INT,
    ts TIMESTAMP,
    tstz TIMESTAMPTZ,
    m pei_mood
);

-- @sqlstate
CREATE INDEX pei_bad_now ON pei_imm (now());
-- @sqlstate
CREATE INDEX pei_bad_rand ON pei_imm (random());
-- @sqlstate
CREATE INDEX pei_bad_seq ON pei_imm (nextval('pei_seq'));
-- @sqlstate
CREATE INDEX pei_bad_tz1 ON pei_imm ((ts::timestamptz));
-- @sqlstate
CREATE INDEX pei_bad_tz2 ON pei_imm ((tstz::date));
-- @sqlstate
CREATE INDEX pei_bad_tz3 ON pei_imm ((tstz::text));
-- @sqlstate
CREATE INDEX pei_bad_tz4 ON pei_imm (date_trunc('day', tstz));
-- @sqlstate
CREATE INDEX pei_bad_enum ON pei_imm ((m::text));
-- @sqlstate
CREATE INDEX pei_bad_nonbool ON pei_imm (a) WHERE a + 1;

-- 6. Catalog & constraint exclusion + FK rejection
SELECT COUNT(*) FROM pg_constraint
    WHERE conrelid = 'pei_users'::regclass AND contype = 'u';
SELECT COUNT(*) FROM information_schema.table_constraints
    WHERE table_name = 'pei_users' AND constraint_type = 'UNIQUE';
SELECT i.indisunique, i.indpred IS NOT NULL AS has_pred, i.indexprs IS NOT NULL AS has_exprs
    FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid
    WHERE c.relname IN ('pei_users_active_email', 'pei_nums_sum_desc', 'pei_nums_norm_a', 'pei_nums_active_lower_email')
    ORDER BY c.relname;

-- Foreign key cannot reference partial unique index
-- @error
CREATE TABLE pei_child (id INT PRIMARY KEY, email TEXT REFERENCES pei_users(email));

-- 7. ALTER TABLE (RENAME, ALTER TYPE, DROP CASCADE) & TRUNCATE
ALTER TABLE pei_nums RENAME COLUMN email TO mail;
SELECT id FROM pei_nums WHERE lower(mail) = 'bob@ex.com';

ALTER TABLE pei_nums ALTER COLUMN a TYPE BIGINT;
SELECT id FROM pei_nums WHERE (a + b) = 33;

-- Incompatible ALTER COLUMN TYPE with lower(mail) fails
-- @error
ALTER TABLE pei_nums ALTER COLUMN mail TYPE INT USING 1;

-- TRUNCATE preserves partial expression unique index
TRUNCATE TABLE pei_nums;
INSERT INTO pei_nums VALUES (1, 'Test@Ex.com', 1, 2, true);
-- @sqlstate
INSERT INTO pei_nums VALUES (2, 'test@ex.com', 3, 4, true);

-- 8. Type-erasure soundness: integer vs decimal division (expression, partial, ON CONFLICT)
DROP TABLE IF EXISTS pei_div;
CREATE TABLE pei_div (id INT PRIMARY KEY, k INT, a INT, v INT);
INSERT INTO pei_div VALUES (1, 10, 1, 100), (2, 20, 2, 200), (3, 30, 3, 300), (4, 40, 4, 400);
CREATE INDEX pei_div_int ON pei_div ((a / 2));
CREATE INDEX pei_div_part_dec ON pei_div (id) WHERE (a / 2.0) = 1.0;
CREATE INDEX pei_div_part_int ON pei_div (a) WHERE (a / 2) > 0;
CREATE UNIQUE INDEX pei_div_uq_dec ON pei_div (k) WHERE (a / 2.0) = 1.0;

SELECT id FROM pei_div WHERE (a / 2.0) = 1.5 ORDER BY id;
SELECT id FROM pei_div WHERE (a / 2.0) > 1.2 ORDER BY id;
SELECT id FROM pei_div WHERE (a / 2.0) IN (1.5, 2.0) ORDER BY id;
SELECT id FROM pei_div WHERE (a / 2) = 1 ORDER BY id;
SELECT id FROM pei_div WHERE (a / 2.0) > 0 ORDER BY id;
-- @sqlstate
INSERT INTO pei_div VALUES (5, 30, 3, 500) ON CONFLICT (k) WHERE (a / 2) = 1 DO UPDATE SET v = 999;

-- 9. Extended IMMUTABLE allowlist & temporal/enum literals + ALTER COLUMN TYPE
DROP TABLE IF EXISTS pei_edge;
CREATE TABLE pei_edge (
    id INT PRIMARY KEY,
    x INT,
    s TEXT,
    d DATE,
    ts TIMESTAMP,
    tz TIMESTAMPTZ,
    tm TIME,
    f FLOAT8,
    m pei_mood,
    tzarr TIMESTAMPTZ[],
    darr DATE[]
);

-- Reject non-immutable casts, temporal arrays, TZ-dependent comparisons, and time AT TIME ZONE
-- @sqlstate
CREATE INDEX pei_bad_tz_time ON pei_edge ((tz::time));
-- @sqlstate
CREATE INDEX pei_bad_tzarr ON pei_edge ((tzarr::text));
-- @sqlstate
CREATE INDEX pei_bad_darr ON pei_edge ((darr::text));
-- @sqlstate
CREATE INDEX pei_bad_arr_lit ON pei_edge ((ARRAY[tz]::text));
-- @sqlstate
CREATE INDEX pei_bad_idf ON pei_edge (id) WHERE tz IS DISTINCT FROM ts;
-- @sqlstate
CREATE INDEX pei_bad_case_tz ON pei_edge ((CASE tz WHEN ts THEN 1 ELSE 0 END));
-- @sqlstate
CREATE INDEX pei_bad_tm_atz ON pei_edge ((tm AT TIME ZONE 'UTC'));
-- @sqlstate
CREATE INDEX pei_bad_str_tz ON pei_edge ((s::timestamptz));

-- Accept PG 19 IMMUTABLE expressions and constant temporal/enum literals
CREATE INDEX pei_ok_to_ts ON pei_edge ((to_timestamp(f)));
CREATE INDEX pei_ok_tm_txt ON pei_edge ((tm::text));
CREATE INDEX pei_ok_tz_lit ON pei_edge (id) WHERE tz > TIMESTAMPTZ '2026-01-01 00:00:00+00';
CREATE INDEX pei_ok_tz_str ON pei_edge (id) WHERE tz > '2026-01-01 00:00:00+00';
CREATE INDEX pei_ok_date_bin ON pei_edge ((date_bin(INTERVAL '1 hour', tz, TIMESTAMPTZ '2020-01-01 00:00:00+00')));
CREATE INDEX pei_ok_date_pred ON pei_edge (x) WHERE d > DATE '2026-01-01';
CREATE UNIQUE INDEX pei_ok_enum_pred ON pei_edge (x) WHERE m = 'happy';

INSERT INTO pei_edge (id, x, d, m) VALUES
    (1, 10, DATE '2026-05-01', 'happy'),
    (2, 10, DATE '2026-05-01', 'sad');
ALTER TABLE pei_edge ALTER COLUMN x TYPE BIGINT;
ALTER TABLE pei_edge ALTER COLUMN d TYPE TIMESTAMP;
-- Enum partial unique index still enforces uniqueness after ALTER COLUMN TYPE
-- @sqlstate
INSERT INTO pei_edge (id, x, m) VALUES (3, 10, 'happy');
SELECT id, x FROM pei_edge WHERE m = 'happy' ORDER BY id;

-- 10. Multi-arbiter ON CONFLICT inference
DROP TABLE IF EXISTS pei_ma1;
CREATE TABLE pei_ma1 (id INT PRIMARY KEY, email TEXT, active BOOL, v INT);
CREATE UNIQUE INDEX pei_ma1_part ON pei_ma1 (email) WHERE active = true;
CREATE UNIQUE INDEX pei_ma1_full ON pei_ma1 (email);
INSERT INTO pei_ma1 VALUES (1, 'a@b.com', false, 10);
INSERT INTO pei_ma1 VALUES (2, 'a@b.com', false, 20)
    ON CONFLICT (email) WHERE active = true DO NOTHING;
INSERT INTO pei_ma1 VALUES (3, 'a@b.com', false, 99)
    ON CONFLICT (email) WHERE active = true DO UPDATE SET v = EXCLUDED.v;
SELECT id, email, active, v FROM pei_ma1 ORDER BY id;

DROP TABLE IF EXISTS pei_ma2;
CREATE TABLE pei_ma2 (id INT PRIMARY KEY, k TEXT, a INT, b INT, v INT);
CREATE UNIQUE INDEX pei_ma2_a ON pei_ma2 (k) WHERE a = 1;
CREATE UNIQUE INDEX pei_ma2_b ON pei_ma2 (k) WHERE b = 1;
INSERT INTO pei_ma2 VALUES (1, 'x', 1, 0, 10), (2, 'y', 0, 1, 20);
INSERT INTO pei_ma2 VALUES (4, 'y', 1, 1, 40)
    ON CONFLICT (k) WHERE a = 1 AND b = 1 DO NOTHING;
INSERT INTO pei_ma2 VALUES (5, 'y', 1, 1, 50)
    ON CONFLICT (k) WHERE a = 1 AND b = 1 DO UPDATE SET v = EXCLUDED.v;
SELECT id, k, v FROM pei_ma2 ORDER BY id;

-- 11. pg_index.indoption bitmask (0x0003 for DESC, matching PG 19 int2vector wire text)
SELECT c.relname, i.indoption::text
    FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid
    WHERE c.relname IN ('pei_nums_sum_desc', 'pei_nums_norm_a')
    ORDER BY c.relname;

-- 12. Session TimeZone folding for offset-less TIMESTAMPTZ literals in CREATE INDEX & ON CONFLICT
SET TimeZone = 'Asia/Tokyo';
CREATE TABLE pei_tz_tok (id INT PRIMARY KEY, k TEXT, tz TIMESTAMPTZ);
CREATE UNIQUE INDEX pei_uq_tok ON pei_tz_tok (k) WHERE tz > TIMESTAMPTZ '2026-01-01 12:00:00';
INSERT INTO pei_tz_tok VALUES (1, 'dup', '2026-01-01 05:00:00+00');
INSERT INTO pei_tz_tok VALUES (2, 'dup', '2026-01-01 06:00:00+00');
CREATE TABLE pei_tz_tok2 (id INT PRIMARY KEY, k TEXT, tz TIMESTAMPTZ);
CREATE UNIQUE INDEX pei_uq_tok2 ON pei_tz_tok2 (k) WHERE tz > '2026-01-01 00:00:00';
INSERT INTO pei_tz_tok2 VALUES (1, 'dup', '2025-12-31 20:00:00+00');
INSERT INTO pei_tz_tok2 VALUES (2, 'dup', '2025-12-31 20:00:00+00');
SELECT id, k FROM pei_tz_tok ORDER BY id;
SELECT id, k FROM pei_tz_tok2 ORDER BY id;

CREATE TABLE pei_oc_tok (id INT PRIMARY KEY, k TEXT, tz TIMESTAMPTZ);
CREATE UNIQUE INDEX pei_uq_oc_tok ON pei_oc_tok (k) WHERE tz > TIMESTAMPTZ '2025-12-31 20:00:00+00';
INSERT INTO pei_oc_tok VALUES (1, 'a', '2026-01-01 06:00:00+00');
INSERT INTO pei_oc_tok VALUES (2, 'a', '2026-01-01 07:00:00+00')
    ON CONFLICT (k) WHERE tz > '2026-01-01 00:00:00' DO NOTHING;

SET TimeZone = 'America/New_York';
CREATE TABLE pei_tz_ny (id INT PRIMARY KEY, k TEXT, tz TIMESTAMPTZ);
CREATE UNIQUE INDEX pei_uq_ny ON pei_tz_ny (k) WHERE tz > TIMESTAMPTZ '2026-01-01 00:00:00';
INSERT INTO pei_tz_ny VALUES (1, 'dup', '2026-01-01 02:00:00+00');
INSERT INTO pei_tz_ny VALUES (2, 'dup', '2026-01-01 02:00:00+00');
SELECT id, k FROM pei_tz_ny ORDER BY id;

CREATE TABLE pei_db_ny (id INT PRIMARY KEY, tz TIMESTAMPTZ);
CREATE UNIQUE INDEX pei_uq_db_ny ON pei_db_ny ((date_bin(INTERVAL '1 day', tz, TIMESTAMPTZ '2020-01-01 00:00:00')));
INSERT INTO pei_db_ny VALUES (1, '2026-01-01 02:00:00+00'), (2, '2026-01-01 06:00:00+00');
SELECT id FROM pei_db_ny ORDER BY id;

CREATE TABLE pei_oc_ny (id INT PRIMARY KEY, k TEXT, tz TIMESTAMPTZ);
CREATE UNIQUE INDEX pei_uq_oc_ny ON pei_oc_ny (k) WHERE tz > TIMESTAMPTZ '2026-01-01 03:00:00+00';
INSERT INTO pei_oc_ny VALUES (1, 'a', '2026-01-01 06:00:00+00');
INSERT INTO pei_oc_ny VALUES (2, 'a', '2026-01-01 07:00:00+00')
    ON CONFLICT (k) WHERE tz > '2026-01-01 00:00:00' DO NOTHING;
SELECT id, k FROM pei_oc_ny ORDER BY id;
RESET TimeZone;

-- 13. Decimal display-scale preservation in expression matching (`s || 1.0` != `s || 1.00`)
CREATE TABLE pei_dec_cat (id INT PRIMARY KEY, s TEXT);
INSERT INTO pei_dec_cat SELECT g, 'v' || g || '_' FROM generate_series(1, 50) g;
CREATE INDEX pei_ix_dec_cat ON pei_dec_cat ((s || 1.0));
SELECT id FROM pei_dec_cat WHERE (s || 1.00) = 'v1_1.00';

-- 14. Scale-0 Decimal (`2e0`) and enum cast (`m::pei_mood`) across ALTER COLUMN TYPE
CREATE TABLE pei_scale0 (id INT PRIMARY KEY, k TEXT, a INT, m pei_mood);
CREATE UNIQUE INDEX pei_uq_scale0 ON pei_scale0 (k) WHERE (a / 2e0) = 1.0;
CREATE INDEX pei_ix_enum_cast ON pei_scale0 ((m::pei_mood));
INSERT INTO pei_scale0 VALUES (1, 'x', 2, 'happy'), (2, 'x', 3, 'sad');
ALTER TABLE pei_scale0 ALTER COLUMN a TYPE BIGINT;
ALTER TABLE pei_scale0 ALTER COLUMN m TYPE pei_mood;
SELECT id, k, a, m FROM pei_scale0 ORDER BY id;

-- 15. Remaining PG 19 IMMUTABLE rejections (array<->text, date AT TIME ZONE, array_position)
CREATE TABLE pei_imm2 (id INT PRIMARY KEY, i4 INT, s TEXT, d DATE, ts TIMESTAMP, tz TIMESTAMPTZ, i_arr INT[], s_arr TEXT[], b_arr BOOLEAN[], tm_arr TIME[]);
CREATE INDEX pei_bad_iarr ON pei_imm2 ((i_arr::text));
CREATE INDEX pei_bad_sarr ON pei_imm2 ((s_arr::text));
CREATE INDEX pei_bad_barr ON pei_imm2 ((b_arr::text));
CREATE INDEX pei_bad_tmarr ON pei_imm2 ((tm_arr::text));
CREATE INDEX pei_bad_arrlit ON pei_imm2 ((ARRAY[i4, i4]::text));
CREATE INDEX pei_bad_s_iarr ON pei_imm2 ((s::int[]));
CREATE INDEX pei_bad_s_sarr ON pei_imm2 ((s::text[]));
CREATE INDEX pei_bad_s_barr ON pei_imm2 ((s::boolean[]));
CREATE INDEX pei_bad_date_atz ON pei_imm2 ((d AT TIME ZONE 'UTC'));
CREATE INDEX pei_bad_arr_pos ON pei_imm2 ((array_position(ARRAY[tz], ts)));

-- 16. ANY/ALL array predicates and JSONB cast predicates
CREATE TABLE pei_any (id INT PRIMARY KEY, x INT, arr INT[], jb JSONB);
CREATE INDEX pei_ix_any_eq ON pei_any (id) WHERE x = ANY(arr);
CREATE INDEX pei_ix_any_gt ON pei_any (id) WHERE x > ANY(arr);
CREATE INDEX pei_ix_jb_cont ON pei_any (id) WHERE jb @> '{"k":1}'::jsonb;
INSERT INTO pei_any VALUES (1, 5, ARRAY[1, 5, 9], '{"k":1,"v":"a"}'), (2, 2, ARRAY[3, 4], '{"k":2}');
SELECT id FROM pei_any WHERE x = ANY(arr) ORDER BY id;
SELECT id FROM pei_any WHERE x > ANY(arr) ORDER BY id;
SELECT id FROM pei_any WHERE jb @> '{"k":1}'::jsonb ORDER BY id;

-- 17. DATE_BIN immutability parity (5 rejected with 42P17, 4 accepted)
CREATE TABLE pei_dbm (id INT PRIMARY KEY, d DATE, ts TIMESTAMP, tstz TIMESTAMPTZ);
CREATE INDEX pei_dbm_bad_1 ON pei_dbm ((date_bin(INTERVAL '1 day', tstz, ts)));
CREATE INDEX pei_dbm_bad_2 ON pei_dbm ((date_bin(INTERVAL '1 day', ts, tstz)));
CREATE INDEX pei_dbm_bad_3 ON pei_dbm ((date_bin(INTERVAL '1 day', tstz, d)));
CREATE INDEX pei_dbm_bad_4 ON pei_dbm ((date_bin(INTERVAL '1 day', d, tstz)));
CREATE INDEX pei_dbm_bad_5 ON pei_dbm ((date_bin(INTERVAL '1 day', d, d)));
CREATE INDEX pei_dbm_ok_1 ON pei_dbm ((date_bin(INTERVAL '1 day', d, ts)));
CREATE INDEX pei_dbm_ok_2 ON pei_dbm ((date_bin(INTERVAL '1 day', ts, d)));
CREATE INDEX pei_dbm_ok_3 ON pei_dbm ((date_bin(INTERVAL '1 day', ts, TIMESTAMP '2020-01-01 00:00:00')));
CREATE INDEX pei_dbm_ok_4 ON pei_dbm ((date_bin(INTERVAL '1 day', tstz, TIMESTAMPTZ '2020-01-01 00:00:00+00')));

-- 18. Unary negation of negative literals, non-literal IN list, and (ARRAY[...])[1] across ALTER
CREATE TABLE pei_dep4 (id INT PRIMARY KEY, a INT, b INT);
CREATE INDEX pei_neg_int ON pei_dep4 ((a + (-(-2))));
CREATE INDEX pei_neg_dec0 ON pei_dep4 ((a + (-(-2e0))));
CREATE INDEX pei_neg_dec1 ON pei_dep4 ((a + (-(-2.5))));
CREATE INDEX pei_in_nonlit ON pei_dep4 (id) WHERE (a + 1) IN (b, 1);
CREATE INDEX pei_arr_lit_idx ON pei_dep4 (((ARRAY[a, b])[1]));
INSERT INTO pei_dep4 VALUES (1, 10, 11), (2, 20, 1);
ALTER TABLE pei_dep4 ALTER COLUMN a TYPE BIGINT;
SELECT id FROM pei_dep4 WHERE (a + 1) IN (b, 1) ORDER BY id;
SELECT id FROM pei_dep4 WHERE ((ARRAY[a, b])[1]) = 10 ORDER BY id;

-- 19. Bounded array literals (`varchar(2)[]`, `char(3)[]`, `numeric(10, 2)[]`) in partial indexes & queries
CREATE TABLE pei_ba4 (id INT PRIMARY KEY, k TEXT, vc_arr VARCHAR[], ch_arr CHAR(3)[], n_arr NUMERIC[]);
INSERT INTO pei_ba4 VALUES
    (1, 'x', ARRAY['ab', 'ef']::varchar[], ARRAY['a  ']::char(3)[], ARRAY[1.23::numeric]),
    (2, 'y', ARRAY['abcd', 'efgh']::varchar[], ARRAY['ab ']::char(3)[], ARRAY[1.234::numeric]),
    (3, 'z', ARRAY['xy']::varchar[], ARRAY['a  ']::char(3)[], ARRAY[9.99::numeric]);
CREATE INDEX pei_ix_ba_vc ON pei_ba4 (id) WHERE vc_arr = '{abcd,efgh}'::varchar[];
CREATE INDEX pei_ix_ba_num ON pei_ba4 (id) WHERE n_arr = '{1.234}'::numeric[];
CREATE INDEX pei_ix_ba_char ON pei_ba4 (id) WHERE ch_arr = '{a}'::char(3)[];
CREATE UNIQUE INDEX pei_uq_ba_vc ON pei_ba4 (k) WHERE vc_arr = '{abcd,efgh}'::varchar(2)[];
SELECT id FROM pei_ba4 WHERE vc_arr = '{abcd,efgh}'::varchar(2)[];
SELECT id FROM pei_ba4 WHERE n_arr = '{1.234}'::numeric(10, 2)[];
SELECT id FROM pei_ba4 WHERE ch_arr = '{a}'::char(3)[] ORDER BY id;
INSERT INTO pei_ba4 VALUES (4, 'x', ARRAY['ab', 'ef']::varchar[], ARRAY['z']::char(3)[], ARRAY[0::numeric]);
INSERT INTO pei_ba4 VALUES (5, 'y', ARRAY['abcd', 'efgh']::varchar[], ARRAY['z']::char(3)[], ARRAY[0::numeric]);

-- 20. Float32 and scientific Float64 partial/expression indexes across repeated ALTER + ON CONFLICT
CREATE TABLE pei_flt4 (id INT PRIMARY KEY, k INT, f REAL, f4 REAL, d DOUBLE PRECISION);
CREATE UNIQUE INDEX pei_f32_gt1 ON pei_flt4 (k) WHERE f > 1;
CREATE UNIQUE INDEX pei_f32_neg ON pei_flt4 (k) WHERE f > -1;
CREATE UNIQUE INDEX pei_f32_big ON pei_flt4 (k) WHERE f > '1e38';
CREATE UNIQUE INDEX pei_f64_big ON pei_flt4 (k) WHERE d > 1e300;
CREATE INDEX pei_f8_1e40 ON pei_flt4 ((d + 1e40));
CREATE INDEX pei_f4_max ON pei_flt4 ((f4 + 3.4028235e38::real));
INSERT INTO pei_flt4 VALUES (1, 1, 5.0::real, 0.0::real, 1e301), (2, 2, -0.5::real, -1.0::real, 0.0), (3, 3, 2e38::real, 0.0::real, 0.0);
ALTER TABLE pei_flt4 ALTER COLUMN f TYPE REAL;
ALTER TABLE pei_flt4 ALTER COLUMN f4 TYPE REAL;
ALTER TABLE pei_flt4 ALTER COLUMN d TYPE DOUBLE PRECISION;
ALTER TABLE pei_flt4 ALTER COLUMN f TYPE REAL;
ALTER TABLE pei_flt4 ALTER COLUMN f4 TYPE REAL;
ALTER TABLE pei_flt4 ALTER COLUMN d TYPE DOUBLE PRECISION;
INSERT INTO pei_flt4 VALUES (4, 1, 5.0::real, 0.0::real, 1e301) ON CONFLICT (k) WHERE f > 1 DO NOTHING;
INSERT INTO pei_flt4 VALUES (5, 2, -0.5::real, 0.0::real, 0.0) ON CONFLICT (k) WHERE f > -1 DO NOTHING;
INSERT INTO pei_flt4 VALUES (6, 3, 2e38::real, 0.0::real, 0.0) ON CONFLICT (k) WHERE f > '1e38' DO NOTHING;
INSERT INTO pei_flt4 VALUES (7, 1, 0.0::real, 0.0::real, 1e301) ON CONFLICT (k) WHERE d > 1e300 DO NOTHING;
SELECT id FROM pei_flt4 ORDER BY id;

-- Cleanup
DROP TABLE pei_flt4;
DROP TABLE pei_ba4;
DROP TABLE pei_dep4;
DROP TABLE pei_dbm;
DROP TABLE pei_any;
DROP TABLE pei_imm2;
DROP TABLE pei_scale0;
DROP TABLE pei_dec_cat;
DROP TABLE pei_oc_ny;
DROP TABLE pei_db_ny;
DROP TABLE pei_tz_ny;
DROP TABLE pei_oc_tok;
DROP TABLE pei_tz_tok2;
DROP TABLE pei_tz_tok;
DROP TABLE pei_ma2;
DROP TABLE pei_ma1;
DROP TABLE pei_edge;
DROP TABLE pei_div;
DROP TABLE pei_nums;
DROP TABLE pei_users;
DROP TABLE pei_inv;
DROP TABLE pei_imm;
DROP TYPE pei_mood;
DROP SEQUENCE pei_seq;
