-- Adapted from PostgreSQL pg_regress: refs/postgres/src/test/regress/sql/limit.sql
-- Covers LIMIT, OFFSET, LIMIT 0, OFFSET beyond end, LIMIT/OFFSET with GROUP BY/JOIN/UNION,
-- negative LIMIT/OFFSET errors (2201W/2201X), and FETCH FIRST syntax if supported.

-- @skip[non-goal:explain-plan]: EXPLAIN (costs off) top-N sort plan checks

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

-- SQL:2008 FETCH FIRST/NEXT ... ONLY and WITH TIES
SELECT unique1 FROM onek ORDER BY unique1 FETCH FIRST ROW ONLY;
SELECT unique1 FROM onek ORDER BY unique1 OFFSET 2 ROWS FETCH NEXT 3 ROWS ONLY;
SELECT four FROM onek ORDER BY four ASC FETCH FIRST 2 ROWS WITH TIES;
SELECT four FROM onek ORDER BY four ASC OFFSET 1 ROW FETCH FIRST 2 ROWS WITH TIES;
SELECT four FROM onek ORDER BY four ASC FETCH FIRST 0 ROWS WITH TIES;
(SELECT four FROM onek ORDER BY four ASC) FETCH FIRST 2 ROWS WITH TIES;
(SELECT four FROM onek ORDER BY four ASC OFFSET 1) FETCH FIRST 2 ROWS WITH TIES;
((SELECT four FROM onek ORDER BY four ASC OFFSET 1)) FETCH FIRST 2 ROWS WITH TIES;
(SELECT unique1 FROM onek ORDER BY unique1 ASC FETCH FIRST 2 ROWS ONLY) OFFSET 1;
SELECT four FROM onek WHERE unique1 < 5 UNION ALL SELECT four FROM onek WHERE unique1 >= 25 ORDER BY four ASC FETCH FIRST 2 ROWS WITH TIES;
(SELECT four FROM onek WHERE unique1 < 5 UNION ALL SELECT four FROM onek WHERE unique1 >= 25 ORDER BY four ASC OFFSET 1) FETCH FIRST 2 ROWS WITH TIES;

-- Payload-visible ties normalized per contiguous key group via @tie-keys
-- @tie-keys=four
SELECT four, unique1, stringu1 FROM onek ORDER BY four ASC FETCH FIRST 2 ROWS WITH TIES;
-- @tie-keys=1
SELECT four, unique1 FROM onek ORDER BY four DESC FETCH FIRST 3 ROWS WITH TIES;
-- @tie-keys=four,two
SELECT four, two, unique1 FROM onek ORDER BY four ASC, two ASC FETCH FIRST 5 ROWS WITH TIES;

-- Negative counts / NULL WITH TIES / missing ORDER BY / conflicting clauses match PG 19 SQLSTATEs
-- @sqlstate
SELECT unique1 FROM onek ORDER BY unique1 FETCH FIRST -1 ROWS ONLY;
-- @sqlstate
SELECT unique1 FROM onek ORDER BY unique1 OFFSET -1 ROWS;
-- @sqlstate
SELECT unique1 FROM onek ORDER BY unique1 FETCH FIRST NULL ROWS WITH TIES;
-- @sqlstate
SELECT unique1 FROM onek FETCH FIRST 2 ROWS WITH TIES;
-- @sqlstate
(SELECT four FROM onek ORDER BY four ASC OFFSET 1) OFFSET 1 FETCH FIRST 2 ROWS WITH TIES;
-- @sqlstate
(SELECT four FROM onek ORDER BY four ASC LIMIT 3) FETCH FIRST 2 ROWS WITH TIES;

-- @include _test_teardown.sql
