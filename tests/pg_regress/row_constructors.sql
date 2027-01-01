-- Adapted from PostgreSQL pg_regress: row constructors, tuple comparisons,
-- composite IS [NOT] NULL / IS [NOT] DISTINCT FROM, row BETWEEN, and multi-column IN / NOT IN.

-- @skip[non-goal:composite-types]: standalone composite SELECT ROW(1, 2) / nested ROW(ROW(...))

-- Scalar & multi-column row comparisons (=, <>, <, <=, >, >=)
SELECT (1, 2) = (1, 2), (1, 2) = (1, 3), (1, 2) <> (1, 3), (1, 2) <> (1, 2);
SELECT ROW(1) = ROW(1), ROW(1) <> ROW(2), ROW(1) < ROW(2), ROW(2) <= ROW(2);
SELECT (1, 2) < (1, 3), (1, 2) < (2, 0), (1, 2) <= (1, 2), (2, 1) > (1, 9), (1, 2) >= (1, 3);
SELECT (1, 2, 3) < (1, 2, 4), (1, 2, 3) <= (1, 2, 3), (1, 3, 0) > (1, 2, 9);

-- PostgreSQL 3VL NULL short-circuiting
SELECT (1, NULL) < (2, 0), (1, NULL) < (1, 0), (2, NULL) < (1, 0);
SELECT (1, NULL) <= (2, 0), (1, NULL) <= (1, 0), (2, NULL) <= (1, 0);
SELECT (1, NULL) > (0, 9), (1, NULL) > (1, 9), (0, NULL) > (1, 9);
SELECT (1, NULL) = (2, 0), (1, NULL) = (1, 0), (1, NULL) <> (2, 0), (1, NULL) <> (1, 0);
SELECT (NULL, 1) < (2, 1), (NULL, 1) = (2, 1), (NULL, 1) <> (2, 1);

-- Composite IS NULL vs IS NOT NULL vs NOT (... IS NULL) and ROW()
SELECT (NULL, NULL) IS NULL, (NULL, NULL) IS NOT NULL;
SELECT (1, NULL) IS NULL, (1, NULL) IS NOT NULL, NOT ((1, NULL) IS NULL);
SELECT (1, 2) IS NULL, (1, 2) IS NOT NULL;
SELECT ROW(NULL) IS NULL, ROW(NULL) IS NOT NULL;
SELECT ROW() IS NULL, ROW() IS NOT NULL;

-- IS [NOT] DISTINCT FROM on row constructors
SELECT (1, NULL) IS DISTINCT FROM (1, NULL), (1, NULL) IS NOT DISTINCT FROM (1, NULL);
SELECT (1, NULL) IS DISTINCT FROM (1, 2), (1, NULL) IS NOT DISTINCT FROM (1, 2);
SELECT (1, NULL) IS DISTINCT FROM NULL, (NULL, NULL) IS DISTINCT FROM NULL;
SELECT ROW() IS DISTINCT FROM ROW(), ROW() IS NOT DISTINCT FROM ROW();

-- Row BETWEEN / NOT BETWEEN / BETWEEN SYMMETRIC (including non-leaf scalar & 3VL NULLs)
SELECT (2, 5) BETWEEN (2, 1) AND (2, 9), (2, 5) BETWEEN (2, 6) AND (3, 0);
SELECT (2, 5) NOT BETWEEN (2, 1) AND (2, 4), (2, 5) BETWEEN SYMMETRIC (3, 0) AND (1, 9);
SELECT (2 + 3) BETWEEN SYMMETRIC 10 AND 1, (2 + 3) BETWEEN SYMMETRIC 10 AND 6,
       (2 + 3) NOT BETWEEN SYMMETRIC 10 AND 1, (2 + 3) BETWEEN SYMMETRIC NULL AND 10,
       (2 + 3) BETWEEN SYMMETRIC NULL AND 3, (NULL::int + 1) BETWEEN SYMMETRIC 1 AND 10;

-- Multi-column IN / NOT IN value lists with exact 3VL NULL matrix (including untyped NULL items)
SELECT (1, 2) IN ((1, 2), (3, 4)), (1, 2) IN ((1, 3), (3, 4));
SELECT (1, 2) IN ((1, 2), (1, NULL)), (1, 2) NOT IN ((1, 2), (1, NULL));
SELECT (1, 2) IN ((1, NULL), (2, 2)), (1, 2) NOT IN ((1, NULL), (2, 2));
SELECT (1, 2) NOT IN ((2, NULL), (3, 4));
SELECT (1, NULL) IN ((2, 10), (3, 20)), (1, NULL) IN ((1, 10), (3, 20));
SELECT (1, NULL) NOT IN ((2, 10), (3, 20)), (1, NULL) NOT IN ((1, 10), (3, 20));
SELECT ROW(1) IN (ROW(1), ROW(2)), ROW(3) NOT IN (ROW(1), ROW(2));
SELECT (1, 2) IN (NULL), (1, 2) IN ((1, 2), NULL), (1, 2) IN ((3, 4), NULL);
SELECT (1, 2) NOT IN (NULL), (1, 2) NOT IN ((1, 2), NULL), (1, 2) NOT IN ((3, 4), NULL);
SELECT (1, NULL::int) IN ((2, 3), NULL), ROW() IN (NULL), ROW() NOT IN (NULL);

-- Parenthesized subqueries & set-ops in IN / = ANY / <> ALL vs tuple & scalar lists
SELECT (1, 2) IN ((SELECT 1, 2)), (1, 2) = ANY ((SELECT 1, 2)), (1, 2) <> ALL ((SELECT 3, 4));
SELECT (1, 2) IN ((SELECT 1, 2) UNION ALL (SELECT 3, 4)),
       (1, 2) = ANY ((SELECT 1, 2) UNION ALL (SELECT 3, 4)),
       (1, 2) <> ALL ((SELECT 3, 4) UNION ALL (SELECT 5, 6));
SELECT (1, 2) IN ((1, 2)), (1, 2) IN (((1, 2))), 1 IN ((SELECT 1), 2), 1 IN ((SELECT 1) + 0);

-- Table queries, keyset pagination, multi-column IN / NOT IN subqueries, VALUES, correlated
DROP TABLE IF EXISTS pg_rc_a;
DROP TABLE IF EXISTS pg_rc_b;
CREATE TABLE pg_rc_a (id BIGINT PRIMARY KEY, x BIGINT, y BIGINT, s TEXT);
CREATE TABLE pg_rc_b (id BIGINT PRIMARY KEY, u BIGINT, v BIGINT, tag BIGINT);

INSERT INTO pg_rc_a VALUES
    (1, 1, 10, 'alpha'),
    (2, 1, 20, 'beta'),
    (3, 1, NULL, 'gamma'),
    (4, 2, 10, 'delta'),
    (5, 2, 20, 'epsilon'),
    (6, NULL, NULL, 'zeta');

INSERT INTO pg_rc_b VALUES
    (1, 1, 10, 1),
    (2, 2, NULL, 4),
    (3, 3, 30, 5);

SELECT id FROM pg_rc_a WHERE (x, y) > (1, 15) ORDER BY id;
SELECT id FROM pg_rc_a WHERE (x, y) <= (2, 10) ORDER BY id;
SELECT id FROM pg_rc_a WHERE (x, y) IS NULL ORDER BY id;
SELECT id FROM pg_rc_a WHERE (x, y) IS NOT NULL ORDER BY id;
SELECT id FROM pg_rc_a WHERE (x, y) IN ((1, 10), (2, 20)) ORDER BY id;
SELECT id FROM pg_rc_a WHERE (x, y) NOT IN ((1, 10), (2, 20)) ORDER BY id;
SELECT id FROM pg_rc_a WHERE (x, y) IN (SELECT u, v FROM pg_rc_b) ORDER BY id;
SELECT id FROM pg_rc_a WHERE (x, y) NOT IN (SELECT u, v FROM pg_rc_b) ORDER BY id;
SELECT id FROM pg_rc_a WHERE (x, y) NOT IN (SELECT u, v FROM pg_rc_b WHERE tag = 99) ORDER BY id;
SELECT id FROM pg_rc_a WHERE (x, y) IN (VALUES (1, 20), (2, 10)) ORDER BY id;
SELECT id FROM pg_rc_a WHERE (x, y) = ANY (SELECT u, v FROM pg_rc_b) ORDER BY id;
SELECT id FROM pg_rc_a WHERE (x, y) <> ALL (SELECT u, v FROM pg_rc_b WHERE v IS NOT NULL) ORDER BY id;
SELECT id FROM pg_rc_a WHERE (x, y) IN (SELECT u, v FROM pg_rc_b WHERE pg_rc_b.tag = pg_rc_a.id) ORDER BY id;
SELECT id, (x, y) NOT IN (SELECT u, v FROM pg_rc_b WHERE pg_rc_b.tag = pg_rc_a.id) FROM pg_rc_a ORDER BY id;
SELECT id FROM pg_rc_a
  WHERE (x, y) IN ((SELECT u, v FROM pg_rc_b WHERE tag = 1) UNION ALL (SELECT u, v FROM pg_rc_b WHERE tag = 4))
  ORDER BY id;
SELECT id FROM pg_rc_a
  WHERE (x, y) = ANY ((SELECT u, v FROM pg_rc_b WHERE tag = 1) UNION ALL (SELECT u, v FROM pg_rc_b WHERE tag = 5))
  ORDER BY id;
SELECT id FROM pg_rc_a
  WHERE (x, y) <> ALL ((SELECT u, v FROM pg_rc_b WHERE tag = 1) UNION ALL (SELECT u, v FROM pg_rc_b WHERE tag = 5))
  ORDER BY id;

-- Preserve element evaluation (errors & volatile side effects) in ROW(...) IS [NOT] DISTINCT FROM NULL
DROP TABLE IF EXISTS pg_rc_div;
CREATE TABLE pg_rc_div (id BIGINT PRIMARY KEY, a BIGINT, z BIGINT);
INSERT INTO pg_rc_div VALUES (1, 1, 0);
-- @sqlstate
SELECT ROW(a, 1 / z) IS DISTINCT FROM NULL FROM pg_rc_div WHERE id = 1;
-- @sqlstate
SELECT ROW(a, 1 / z) IS NOT DISTINCT FROM NULL FROM pg_rc_div WHERE id = 1;
-- Constant element errors in ROW(...) op NULL must not be silently folded away
-- @sqlstate
SELECT ROW(1 / 0, 2) = NULL;
-- @sqlstate
SELECT ROW(1, 1 / 0) <> NULL;
-- @sqlstate
SELECT NULL = ROW(1 / 0, 2);
SELECT ROW() = NULL, ROW() <> NULL, ROW() < NULL, ROW(1, 2) = NULL, ROW(1, 2) <> NULL, NULL = ROW(1, 2);
-- @sqlstate
SELECT () = NULL;
DROP TABLE pg_rc_div;

DROP SEQUENCE IF EXISTS pg_rc_seq;
CREATE SEQUENCE pg_rc_seq START 1;
SELECT nextval('pg_rc_seq');
SELECT ROW(nextval('pg_rc_seq'), 1) IS DISTINCT FROM NULL;
SELECT currval('pg_rc_seq');
SELECT ROW(nextval('pg_rc_seq'), 1) IS NOT DISTINCT FROM NULL;
SELECT currval('pg_rc_seq');
DROP SEQUENCE pg_rc_seq;

-- Error SQLSTATE parity against PostgreSQL
-- @sqlstate
SELECT (1, 2) = (1, 2, 3);
-- @sqlstate
SELECT (1, 'a') = (1, 2);
-- @sqlstate
SELECT (1, 'a'::text) = (1, 2);
-- @sqlstate
SELECT (1, 2) = 1;
-- @sqlstate
SELECT ROW(1) = 1;
-- @sqlstate
SELECT (1, 2) IN (1, 2);
-- @sqlstate
SELECT (1, 2) IN (NULL::int);
-- @sqlstate
SELECT ROW(1) IN ((1));
-- @sqlstate
SELECT (1, 2) IN (SELECT 1);
-- @sqlstate
SELECT (1, 2) IN (SELECT 1, 2, 3);
-- @sqlstate
SELECT ROW() = ROW();
-- @sqlstate
SELECT ROW() IN (ROW());
-- @sqlstate
SELECT ROW() IN (ROW(), NULL);
-- @sqlstate
SELECT (generate_series(1, 3), 10) = (2, 10);

-- Non-UTC session time zone comparisons (PG_BETWEEN_SYMMETRIC, PG_BETWEEN, NULLIF, IS DISTINCT FROM)
DROP TABLE IF EXISTS pg_rc_tz;
CREATE TABLE pg_rc_tz (
    id BIGINT PRIMARY KEY,
    d DATE,
    ts TIMESTAMP,
    lo_tz TIMESTAMPTZ,
    hi_tz TIMESTAMPTZ
);
INSERT INTO pg_rc_tz VALUES
    (1, '2024-01-01', '2024-01-01 00:00:00', '2024-01-01 06:00:00+00', '2024-01-01 03:00:00+00'),
    (2, '2024-01-01', '2024-01-01 00:00:00', '2023-12-31 18:00:00+00', '2023-12-31 14:00:00+00'),
    (3, '2024-03-10', '2024-03-10 01:30:00', '2024-03-10 08:00:00+00', '2024-03-10 06:00:00+00'),
    (4, '2024-03-10', '2024-03-10 03:30:00', '2024-03-10 08:00:00+00', '2024-03-10 06:00:00+00');

SET TIME ZONE 'America/New_York';
SELECT id, d BETWEEN SYMMETRIC '2024-01-01 06:00:00+00'::timestamptz AND hi_tz FROM pg_rc_tz WHERE id = 1;
SELECT id, COALESCE(d, d) BETWEEN SYMMETRIC lo_tz AND hi_tz FROM pg_rc_tz WHERE id IN (1, 2) ORDER BY id;
SELECT id, COALESCE(d, d) NOT BETWEEN SYMMETRIC lo_tz AND hi_tz FROM pg_rc_tz WHERE id IN (1, 2) ORDER BY id;
SELECT id, COALESCE(ts, ts) BETWEEN SYMMETRIC lo_tz AND hi_tz FROM pg_rc_tz ORDER BY id;
SELECT id FROM pg_rc_tz WHERE COALESCE(d, d) BETWEEN SYMMETRIC lo_tz AND hi_tz ORDER BY id;
SELECT id, COALESCE(d, d) BETWEEN hi_tz AND lo_tz FROM pg_rc_tz WHERE id IN (1, 2) ORDER BY id;
SELECT id, COALESCE(ts, ts) BETWEEN SYMMETRIC '2024-03-10 08:00:00+00'::timestamptz AND '2024-03-10 06:00:00+00'::timestamptz
  FROM pg_rc_tz WHERE id IN (3, 4) ORDER BY id;
SELECT id, NULLIF(d, '2024-01-01 05:00:00+00'::timestamptz) IS NULL,
       d IS DISTINCT FROM '2024-01-01 05:00:00+00'::timestamptz,
       d IS NOT DISTINCT FROM '2024-01-01 05:00:00+00'::timestamptz
  FROM pg_rc_tz WHERE id = 1;

-- TZ-aware 1-element ROW(...) / scalar IN, NOT IN, VALUES, = ANY, <> ALL, Apply, and DISTINCT ON
DROP TABLE IF EXISTS pg_rc_tz_a;
DROP TABLE IF EXISTS pg_rc_tz_ny;
DROP TABLE IF EXISTS pg_rc_tz_jst;
DROP TABLE IF EXISTS pg_rc_tz_d;
CREATE TABLE pg_rc_tz_a (id BIGINT PRIMARY KEY, grp BIGINT, d DATE, ts TIMESTAMP, tz TIMESTAMPTZ);
INSERT INTO pg_rc_tz_a VALUES
    (1, 1, DATE '2024-01-01', TIMESTAMP '2024-01-01 00:00:00', TIMESTAMPTZ '2024-01-01 05:00:00+00'),
    (2, 1, DATE '2024-03-11', TIMESTAMP '2024-03-11 00:00:00', TIMESTAMPTZ '2023-12-31 15:00:00+00'),
    (3, 2, DATE '2024-06-15', TIMESTAMP '2024-06-15 00:00:00', TIMESTAMPTZ '2024-01-01 00:00:00+00'),
    (4, 1, DATE '2024-01-01', TIMESTAMP '2024-01-01 00:00:00', TIMESTAMPTZ '2024-03-11 04:00:00+00'),
    (5, 2, NULL, NULL, NULL);
CREATE TABLE pg_rc_tz_ny (id BIGINT PRIMARY KEY, grp BIGINT, tz TIMESTAMPTZ);
INSERT INTO pg_rc_tz_ny VALUES
    (1, 1, TIMESTAMPTZ '2024-01-01 05:00:00+00'),
    (2, 1, TIMESTAMPTZ '2024-03-11 04:00:00+00'),
    (3, 2, TIMESTAMPTZ '2024-01-01 00:00:00+00');
CREATE TABLE pg_rc_tz_jst (id BIGINT PRIMARY KEY, grp BIGINT, tz TIMESTAMPTZ);
INSERT INTO pg_rc_tz_jst VALUES
    (1, 1, TIMESTAMPTZ '2023-12-31 15:00:00+00'),
    (2, 1, TIMESTAMPTZ '2024-03-10 15:00:00+00'),
    (3, 2, TIMESTAMPTZ '2024-01-01 00:00:00+00');
CREATE TABLE pg_rc_tz_d (id BIGINT PRIMARY KEY, d DATE);
INSERT INTO pg_rc_tz_d VALUES (1, DATE '2024-01-01'), (2, DATE '2024-03-11');

SELECT id, ROW(d) IN (SELECT tz FROM pg_rc_tz_ny), ROW(d) NOT IN (SELECT tz FROM pg_rc_tz_ny)
  FROM pg_rc_tz_a ORDER BY id;
SELECT id, ROW(d) IN (SELECT tz FROM pg_rc_tz_ny UNION ALL SELECT NULL::timestamptz),
           ROW(d) NOT IN (SELECT tz FROM pg_rc_tz_ny UNION ALL SELECT NULL::timestamptz)
  FROM pg_rc_tz_a ORDER BY id;
SELECT id, ROW(ts) IN (SELECT tz FROM pg_rc_tz_ny), ROW(tz) IN (SELECT d FROM pg_rc_tz_d)
  FROM pg_rc_tz_a ORDER BY id;
SELECT id, ROW(d) IN (VALUES (TIMESTAMPTZ '2024-01-01 05:00:00+00'), (TIMESTAMPTZ '2024-03-11 04:00:00+00'))
  FROM pg_rc_tz_a ORDER BY id;
SELECT DISTINCT ON (d) id, d FROM pg_rc_tz_a
  WHERE ROW(d) IN (SELECT tz FROM pg_rc_tz_ny) ORDER BY d, id;
SELECT id, d = ANY (SELECT tz FROM pg_rc_tz_ny), d <> ALL (SELECT tz FROM pg_rc_tz_ny)
  FROM pg_rc_tz_a ORDER BY id;
SELECT a.id, ROW(a.d) IN (SELECT b.tz FROM pg_rc_tz_ny b WHERE b.grp = a.grp ORDER BY b.id LIMIT 5)
  FROM pg_rc_tz_a a ORDER BY a.id;

SET TIME ZONE 'Asia/Tokyo';
SELECT TIMESTAMP '2024-01-01 09:30:00' BETWEEN SYMMETRIC TIMESTAMPTZ '2024-01-01 01:00:00+00' AND TIMESTAMPTZ '2024-01-01 00:00:00+00';
SELECT id, COALESCE(d, d) BETWEEN SYMMETRIC lo_tz AND hi_tz FROM pg_rc_tz WHERE id IN (1, 2) ORDER BY id;
SELECT id, COALESCE(ts, ts) BETWEEN SYMMETRIC lo_tz AND hi_tz FROM pg_rc_tz WHERE id IN (1, 2) ORDER BY id;
SELECT id FROM pg_rc_tz WHERE COALESCE(d, d) BETWEEN SYMMETRIC lo_tz AND hi_tz ORDER BY id;
SELECT id, ROW(d) IN (SELECT tz FROM pg_rc_tz_jst), ROW(d) NOT IN (SELECT tz FROM pg_rc_tz_jst)
  FROM pg_rc_tz_a ORDER BY id;
SELECT id, ROW(ts) IN (SELECT tz FROM pg_rc_tz_jst), ROW(tz) IN (SELECT d FROM pg_rc_tz_d)
  FROM pg_rc_tz_a ORDER BY id;
SELECT id, ROW(d) IN (VALUES (TIMESTAMPTZ '2023-12-31 15:00:00+00'), (TIMESTAMPTZ '2024-03-10 15:00:00+00'))
  FROM pg_rc_tz_a ORDER BY id;
SELECT DISTINCT ON (d) id, d FROM pg_rc_tz_a
  WHERE ROW(d) IN (SELECT tz FROM pg_rc_tz_jst) ORDER BY d, id;
SELECT id, d = ANY (SELECT tz FROM pg_rc_tz_jst), d <> ALL (SELECT tz FROM pg_rc_tz_jst)
  FROM pg_rc_tz_a ORDER BY id;
SELECT a.id, ROW(a.d) IN (SELECT b.tz FROM pg_rc_tz_jst b WHERE b.grp = a.grp ORDER BY b.id LIMIT 5)
  FROM pg_rc_tz_a a ORDER BY a.id;
RESET TIME ZONE;
DROP TABLE pg_rc_tz_d;
DROP TABLE pg_rc_tz_jst;
DROP TABLE pg_rc_tz_ny;
DROP TABLE pg_rc_tz_a;
DROP TABLE pg_rc_tz;

DROP TABLE pg_rc_a;
DROP TABLE pg_rc_b;
