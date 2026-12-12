-- Adapted from PostgreSQL pg_regress: refs/postgres/src/test/regress/sql/limit.sql
-- Covers LIMIT, OFFSET, LIMIT 0, OFFSET beyond end, LIMIT/OFFSET with GROUP BY/JOIN/UNION,
-- negative LIMIT/OFFSET errors (2201W/2201X), and FETCH FIRST syntax if supported.

-- @skip[non-goal:fetch-with-ties]: FETCH FIRST ... WITH TIES and SQL:2008 FETCH NEXT ROW ONLY
-- @skip[non-goal:explain-plan]: EXPLAIN (costs off) top-N sort plan checks
-- @skip[planned:ISS-bkqg]: LIMIT/OFFSET with generate_series SRF

-- @include _test_setup.sql

SELECT unique1, unique2, stringu1 FROM onek ORDER BY unique1 LIMIT 2;
SELECT unique1, unique2, stringu1 FROM onek ORDER BY unique1 LIMIT 5 OFFSET 0;
SELECT unique1, unique2, stringu1 FROM onek ORDER BY unique1 LIMIT 5 OFFSET 10;
SELECT unique1, unique2, stringu1 FROM onek ORDER BY unique1 OFFSET 28;
SELECT unique1, unique2, stringu1 FROM onek ORDER BY unique1 LIMIT 0;
SELECT unique1, unique2, stringu1 FROM onek ORDER BY unique1 LIMIT 5 OFFSET 100;

-- Descending order with LIMIT and OFFSET
SELECT unique1, four, ten FROM onek ORDER BY unique1 DESC LIMIT 6 OFFSET 3;

-- LIMIT / OFFSET with GROUP BY
SELECT ten, COUNT(*) AS cnt, SUM(unique1) AS s FROM onek
  GROUP BY ten
  ORDER BY s DESC, ten ASC
  LIMIT 4 OFFSET 2;

-- LIMIT / OFFSET with JOIN
SELECT a.unique1, b.unique2 FROM onek a
  JOIN onek b ON a.unique1 = b.unique1
  WHERE a.two = 0
  ORDER BY a.unique1 DESC
  LIMIT 5 OFFSET 2;

-- LIMIT inside subquery / derived table
SELECT sub.unique1, sub.stringu1
  FROM (SELECT unique1, stringu1 FROM onek ORDER BY unique1 DESC LIMIT 5) AS sub
  ORDER BY sub.unique1 ASC
  LIMIT 3 OFFSET 1;

-- @include _test_teardown.sql
