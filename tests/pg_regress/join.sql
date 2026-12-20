-- Adapted from PostgreSQL pg_regress: refs/postgres/src/test/regress/sql/join.sql
-- Covers INNER JOIN, LEFT [OUTER] JOIN, CROSS JOIN, comma joins, self-joins, multi-way joins,
-- ON vs WHERE filter placement for LEFT JOIN, NULL key non-matching, and join + GROUP BY/ORDER BY.

-- @skip[planned:ISS-xwph]: RIGHT JOIN, FULL OUTER JOIN, LATERAL joins, correlated EXISTS/scalar subqueries in JOIN ON
-- @skip[non-goal:natural-using-join]: NATURAL JOIN and JOIN ... USING (...)
-- @skip[non-goal:explain-plan]: EXPLAIN (costs off) join-order and pushdown plan checks

-- @include _test_setup.sql

DROP TABLE IF EXISTS pg_j1;
DROP TABLE IF EXISTS pg_j2;
DROP TABLE IF EXISTS pg_j3;

CREATE TABLE pg_j1 (id BIGINT PRIMARY KEY, i BIGINT, j BIGINT, t TEXT);
CREATE TABLE pg_j2 (id BIGINT PRIMARY KEY, i BIGINT, k BIGINT);
CREATE TABLE pg_j3 (id BIGINT PRIMARY KEY, k BIGINT, label TEXT);

INSERT INTO pg_j1 VALUES
    (1, 1, 4, 'one'),
    (2, 2, 3, 'two'),
    (3, 3, 2, 'three'),
    (4, 4, 1, 'four'),
    (5, 5, 0, 'five'),
    (6, 6, 6, 'six'),
    (7, 7, 7, 'seven'),
    (8, 8, 8, 'eight'),
    (9, 0, NULL, 'zero'),
    (10, NULL, NULL, 'null'),
    (11, NULL, 0, 'zero_null');

INSERT INTO pg_j2 VALUES
    (1, 1, -1),
    (2, 2, 2),
    (3, 3, -3),
    (4, 2, 4),
    (5, 5, -5),
    (6, 5, -5),
    (7, 0, NULL),
    (8, NULL, NULL),
    (9, NULL, 0);

INSERT INTO pg_j3 VALUES
    (1, -1, 'neg_one'),
    (2, 2, 'pos_two'),
    (3, 4, 'pos_four'),
    (4, -5, 'neg_five');

-- INNER JOIN (NULL keys must never match NULL keys)
SELECT a.id, a.i, a.t, b.id, b.k
  FROM pg_j1 a INNER JOIN pg_j2 b ON a.i = b.i
  ORDER BY a.id, b.id;

-- Implicit comma join with compound predicate
SELECT a.id, a.i, b.id, b.k
  FROM pg_j1 a, pg_j2 b
  WHERE a.i = b.i AND a.j > 0
  ORDER BY a.id, b.id;

-- LEFT OUTER JOIN: unmatched left rows produce NULL right columns
SELECT a.id, a.i, a.t, b.id, b.k
  FROM pg_j1 a LEFT JOIN pg_j2 b ON a.i = b.i
  ORDER BY a.id, b.id ASC NULLS LAST;

-- LEFT JOIN anti-join pattern (WHERE right.id IS NULL)
SELECT a.id, a.i, a.t
  FROM pg_j1 a LEFT JOIN pg_j2 b ON a.i = b.i
  WHERE b.id IS NULL
  ORDER BY a.id;

-- ON filter vs WHERE filter distinction in LEFT JOIN
SELECT a.id, a.i, b.id, b.k
  FROM pg_j1 a LEFT JOIN pg_j2 b ON a.i = b.i AND b.k > 0
  ORDER BY a.id, b.id ASC NULLS LAST;

SELECT a.id, a.i, b.id, b.k
  FROM pg_j1 a LEFT JOIN pg_j2 b ON a.i = b.i
  WHERE b.k > 0
  ORDER BY a.id, b.id;

-- Multi-way INNER + LEFT JOIN chain
SELECT a.id, a.t, b.k, c.label
  FROM pg_j1 a
  INNER JOIN pg_j2 b ON a.i = b.i
  LEFT JOIN pg_j3 c ON b.k = c.k
  ORDER BY a.id, b.id, c.id ASC NULLS LAST;

-- CROSS JOIN
SELECT a.id, b.id, a.f1 + b.f1 AS s
  FROM int2_tbl a CROSS JOIN int2_tbl b
  WHERE a.id <= 3 AND b.id <= 3
  ORDER BY a.id, b.id;

-- Self-join on onek
SELECT a.unique1, b.unique1, a.four
  FROM onek a INNER JOIN onek b ON a.four = b.four AND b.unique1 = a.unique1 + 4
  WHERE a.unique1 < 12
  ORDER BY a.unique1;

-- Join combined with GROUP BY and aggregates
SELECT a.i, COUNT(*) AS match_cnt, SUM(b.k) AS sum_k
  FROM pg_j1 a LEFT JOIN pg_j2 b ON a.i = b.i
  WHERE a.i IS NOT NULL
  GROUP BY a.i
  ORDER BY a.i;

-- Expression-key equi-joins (hash join over computed join keys)
SELECT a.id, b.id
  FROM pg_j1 a INNER JOIN pg_j2 b ON a.i = b.i + 1
  ORDER BY a.id, b.id;
SELECT a.id, b.id
  FROM pg_j1 a LEFT JOIN pg_j2 b ON a.i * 2 = b.i + 2
  ORDER BY a.id, b.id ASC NULLS LAST;
SELECT a.id, b.id
  FROM pg_j1 a INNER JOIN pg_j1 b ON LOWER(a.t) = LOWER(b.t) AND a.id <= b.id
  ORDER BY a.id, b.id;

DROP TABLE pg_j3;
DROP TABLE pg_j2;
DROP TABLE pg_j1;

-- @include _test_teardown.sql
