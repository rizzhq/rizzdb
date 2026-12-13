-- Adapted from PostgreSQL pg_regress: refs/postgres/src/test/regress/sql/select.sql
-- Covers WHERE filtering, ORDER BY (ASC/DESC, NULLS FIRST/LAST, expressions, ordinals),
-- qualified columns, VALUES lists, and multi-column sorting.

-- @skip[non-goal:cursor]: DECLARE CURSOR / FETCH / MOVE / SCROLL cursors
-- @skip[non-goal:inherits]: SELECT FROM ONLY parent inheritance scans
-- @skip[non-goal:explain-plan]: EXPLAIN (costs off) plan text assertions
-- @skip[planned:ISS-bkqg]: VALUES(...) as standalone FROM source and lateral functions

-- @include _test_setup.sql

SELECT * FROM onek
  WHERE onek.unique1 < 10
  ORDER BY onek.unique1;

SELECT onek.unique1, onek.stringu1 FROM onek
  WHERE onek.unique1 < 15
  ORDER BY unique1 DESC;

SELECT onek.unique1, onek.stringu1 FROM onek
  WHERE onek.unique1 > 20
  ORDER BY stringu1 ASC, unique1 ASC;

SELECT onek.unique2, onek.stringu1 FROM onek
  WHERE onek.unique2 < 110
  ORDER BY unique2 DESC;

SELECT onek.unique2, onek.stringu1 FROM onek
  WHERE onek.unique2 > 125
  ORDER BY stringu1 DESC, unique2 ASC;

-- Multi-column ORDER BY with mixed ASC/DESC
SELECT unique1, two, four, ten FROM onek
  WHERE unique1 < 12
  ORDER BY two ASC, four DESC, unique1 ASC;

-- ORDER BY with NULLS FIRST / NULLS LAST (PostgreSQL defaults: ASC -> NULLS LAST, DESC -> NULLS FIRST)
DROP TABLE IF EXISTS pg_sel_nulls;
CREATE TABLE pg_sel_nulls (id BIGINT PRIMARY KEY, a BIGINT, b TEXT);
INSERT INTO pg_sel_nulls VALUES (1, 10, 'x'), (2, NULL, 'y'), (3, 5, NULL), (4, 10, NULL), (5, NULL, NULL);

SELECT id, a, b FROM pg_sel_nulls ORDER BY a ASC, id ASC;
SELECT id, a, b FROM pg_sel_nulls ORDER BY a DESC, id ASC;
SELECT id, a, b FROM pg_sel_nulls ORDER BY a ASC NULLS FIRST, id ASC;
SELECT id, a, b FROM pg_sel_nulls ORDER BY a DESC NULLS LAST, id ASC;
SELECT id, a, b FROM pg_sel_nulls ORDER BY a ASC NULLS LAST, b DESC NULLS FIRST, id ASC;

-- ORDER BY expression and alias
SELECT id, COALESCE(a, 0) + id AS score FROM pg_sel_nulls ORDER BY score DESC, id ASC;
SELECT id, a FROM pg_sel_nulls ORDER BY COALESCE(a, -1) ASC, id DESC;

-- ORDER BY 1-based ordinal
SELECT id, a, b FROM pg_sel_nulls ORDER BY 2 ASC NULLS LAST, 1 DESC;

-- Compound boolean predicates on fixtures
SELECT id, f1 FROM int4_tbl WHERE f1 > 0 OR f1 < -100000 ORDER BY id;
SELECT id, q1, q2 FROM int8_tbl WHERE q1 = 123 AND q2 > 500 ORDER BY id;
SELECT id, f1 FROM float8_tbl WHERE f1 BETWEEN -100.0 AND 200.0 ORDER BY id;

-- Output alias shadowing PK column must sort by the alias, not the PK
DROP TABLE IF EXISTS pg_sel_alias;
CREATE TABLE pg_sel_alias (id BIGINT PRIMARY KEY, v BIGINT);
INSERT INTO pg_sel_alias VALUES (1, 30), (2, 20), (3, 10);
SELECT v AS id FROM pg_sel_alias WHERE id >= 1 ORDER BY id LIMIT 1;
SELECT v AS id FROM pg_sel_alias WHERE id >= 1 AND id < 3 ORDER BY id LIMIT 1 OFFSET 1;
SELECT v AS id FROM pg_sel_alias WHERE id >= 1 ORDER BY pg_sel_alias.id LIMIT 1;
DROP TABLE pg_sel_alias;

DROP TABLE pg_sel_nulls;

-- @include _test_teardown.sql
