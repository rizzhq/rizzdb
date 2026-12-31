-- Adapted from PostgreSQL pg_regress: refs/postgres/src/test/regress/sql/join.sql
-- Covers INNER JOIN, LEFT/RIGHT/FULL [OUTER] JOIN, NATURAL joins, CROSS JOIN, comma joins,
-- self-joins, multi-way outer join chains, ON vs WHERE filter placement, NULL key non-matching,
-- and join + GROUP BY/ORDER BY.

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

-- RIGHT [OUTER] JOIN: unmatched right rows (including NULL keys) produce NULL left columns
SELECT a.id, a.i, a.t, b.id, b.k
  FROM pg_j1 a RIGHT JOIN pg_j2 b ON a.i = b.i
  ORDER BY b.id, a.id ASC NULLS LAST;

SELECT a.id, a.i, a.t, b.id, b.k
  FROM pg_j1 a RIGHT OUTER JOIN pg_j2 b ON a.i = b.i AND a.j > 0
  ORDER BY b.id, a.id ASC NULLS LAST;

-- RIGHT JOIN with single-table ON predicate on right table (must NOT filter out unmatched right rows!)
SELECT a.id, a.i, b.id, b.k
  FROM pg_j1 a RIGHT JOIN pg_j2 b ON a.i = b.i AND b.k > 0
  ORDER BY b.id, a.id ASC NULLS LAST;

-- RIGHT JOIN with WHERE filtering left-side NULLs vs right-side column
SELECT a.id, b.id, b.k
  FROM pg_j1 a RIGHT JOIN pg_j2 b ON a.i = b.i
  WHERE a.id IS NULL
  ORDER BY b.id;

SELECT a.id, b.id, b.k
  FROM pg_j1 a RIGHT JOIN pg_j2 b ON a.i = b.i
  WHERE a.j > 0 OR a.j IS NULL
  ORDER BY b.id, a.id ASC NULLS LAST;

-- FULL [OUTER] JOIN: preserves unmatched rows from BOTH sides (including NULL keys)
SELECT a.id, a.i, a.t, b.id, b.k
  FROM pg_j1 a FULL JOIN pg_j2 b ON a.i = b.i
  ORDER BY a.id ASC NULLS LAST, b.id ASC NULLS LAST;

SELECT a.id, a.i, b.id, b.k
  FROM pg_j1 a FULL OUTER JOIN pg_j2 b ON a.i = b.i AND a.j > 0 AND b.k > 0
  ORDER BY a.id ASC NULLS LAST, b.id ASC NULLS LAST;

-- FULL JOIN with WHERE on NULL-supplied columns and constant FALSE/TRUE predicates
SELECT a.id, b.id
  FROM pg_j1 a FULL JOIN pg_j2 b ON a.i = b.i
  WHERE a.id IS NULL OR b.id IS NULL
  ORDER BY a.id ASC NULLS LAST, b.id ASC NULLS LAST;

SELECT a.id, b.id
  FROM pg_j1 a FULL JOIN pg_j2 b ON a.i = b.i
  WHERE a.i = 2 OR b.k = 4
  ORDER BY a.id ASC NULLS LAST, b.id ASC NULLS LAST;

-- RIGHT / FULL JOIN with empty left or empty right side
SELECT a.id, b.id
  FROM (SELECT * FROM pg_j1 WHERE id < 0) a
  RIGHT JOIN pg_j2 b ON a.i = b.i
  ORDER BY b.id;

SELECT a.id, b.id
  FROM pg_j1 a
  RIGHT JOIN (SELECT * FROM pg_j2 WHERE id < 0) b ON a.i = b.i
  ORDER BY a.id;

SELECT a.id, b.id
  FROM (SELECT * FROM pg_j1 WHERE id < 0) a
  FULL JOIN pg_j2 b ON a.i = b.i
  ORDER BY b.id;

SELECT a.id, b.id
  FROM pg_j1 a
  FULL JOIN (SELECT * FROM pg_j2 WHERE id < 0) b ON a.i = b.i
  ORDER BY a.id;

-- Non-equijoin RIGHT JOIN and equi + inequality residual FULL OUTER JOIN
SELECT a.id, b.id
  FROM pg_j1 a RIGHT JOIN pg_j2 b ON a.i < b.k AND a.id <= 3
  WHERE b.id <= 4
  ORDER BY b.id, a.id ASC NULLS LAST;

SELECT a.id, b.id
  FROM (SELECT id, i, j FROM pg_j1 WHERE id <= 5) a
  FULL JOIN (SELECT id, i, k FROM pg_j2 WHERE id <= 6) b ON a.i = b.i AND a.j < b.k
  ORDER BY a.id ASC NULLS LAST, b.id ASC NULLS LAST;

-- Multi-way INNER + LEFT + RIGHT + FULL JOIN chains
SELECT a.id, a.t, b.k, c.label
  FROM pg_j1 a
  INNER JOIN pg_j2 b ON a.i = b.i
  LEFT JOIN pg_j3 c ON b.k = c.k
  ORDER BY a.id, b.id, c.id ASC NULLS LAST;

SELECT a.id, b.id, c.id, c.label
  FROM pg_j1 a
  RIGHT JOIN pg_j2 b ON a.i = b.i
  RIGHT JOIN pg_j3 c ON b.k = c.k
  ORDER BY c.id, b.id ASC NULLS LAST, a.id ASC NULLS LAST;

SELECT a.id, b.id, c.id, c.label
  FROM (SELECT id, i FROM pg_j1 WHERE id <= 4) a
  LEFT JOIN (SELECT id, i, k FROM pg_j2 WHERE id <= 4) b ON a.i = b.i
  FULL JOIN pg_j3 c ON b.k = c.k
  ORDER BY a.id ASC NULLS LAST, b.id ASC NULLS LAST, c.id ASC NULLS LAST;

SELECT a.id, b.id, c.id
  FROM (SELECT id, i FROM pg_j1 WHERE id <= 4) a
  FULL JOIN (SELECT id, i, k FROM pg_j2 WHERE id <= 4) b ON a.i = b.i
  INNER JOIN pg_j3 c ON b.k = c.k
  ORDER BY a.id ASC NULLS LAST, b.id, c.id;

-- NATURAL RIGHT JOIN and NATURAL FULL JOIN (coalesced common columns)
SELECT id, i, j, k
  FROM (SELECT id, i, j FROM pg_j1 WHERE id <= 4) a
  NATURAL RIGHT JOIN (SELECT id, i, k FROM pg_j2 WHERE id <= 5) b
  ORDER BY id;

SELECT id, i, j, k
  FROM (SELECT id, i, j FROM pg_j1 WHERE id <= 4) a
  NATURAL FULL JOIN (SELECT id, i, k FROM pg_j2 WHERE id IN (2, 4, 5)) b
  ORDER BY id, i ASC NULLS LAST, j ASC NULLS LAST, k ASC NULLS LAST;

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

SELECT COALESCE(a.i, b.i) AS grp, COUNT(a.id) AS lcnt, COUNT(b.id) AS rcnt
  FROM pg_j1 a FULL JOIN pg_j2 b ON a.i = b.i
  GROUP BY COALESCE(a.i, b.i)
  ORDER BY grp ASC NULLS LAST;

-- Expression-key equi-joins (hash join over computed join keys)
SELECT a.id, b.id
  FROM pg_j1 a INNER JOIN pg_j2 b ON a.i = b.i + 1
  ORDER BY a.id, b.id;
SELECT a.id, b.id
  FROM pg_j1 a LEFT JOIN pg_j2 b ON a.i * 2 = b.i + 2
  ORDER BY a.id, b.id ASC NULLS LAST;
SELECT a.id, b.id
  FROM pg_j1 a RIGHT JOIN pg_j2 b ON a.i * 2 = b.i + 2
  ORDER BY b.id, a.id ASC NULLS LAST;
SELECT a.id, b.id
  FROM pg_j1 a FULL JOIN pg_j2 b ON a.i * 2 = b.i + 2
  ORDER BY a.id ASC NULLS LAST, b.id ASC NULLS LAST;
SELECT a.id, b.id
  FROM pg_j1 a INNER JOIN pg_j1 b ON LOWER(a.t) = LOWER(b.t) AND a.id <= b.id
  ORDER BY a.id, b.id;

-- JOIN ... USING (...)
SELECT i, a.id AS a_id, b.id AS b_id, a.t, b.k
  FROM pg_j1 a INNER JOIN pg_j2 b USING (i)
  ORDER BY i, a.id, b.id;

DROP TABLE pg_j3;
DROP TABLE pg_j2;
DROP TABLE pg_j1;

-- @include _test_teardown.sql
