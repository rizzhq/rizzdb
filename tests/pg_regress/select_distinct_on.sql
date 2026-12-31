-- Adapted from PostgreSQL pg_regress: SELECT DISTINCT ON (...)
-- Covers single/multi-column keys, prefix permutations, NULL handling, expressions, aliases,
-- ordinals, repeated ORDER BY targets, LIMIT/OFFSET, GROUP BY, window functions, CTEs, and errors.

DROP TABLE IF EXISTS pg_don_tbl;
CREATE TABLE pg_don_tbl (
    id BIGINT PRIMARY KEY,
    grp BIGINT,
    sub BIGINT,
    score BIGINT,
    tag TEXT
);

INSERT INTO pg_don_tbl VALUES
    (1, 1, 1, 10, 'a'),
    (2, 1, 1, 30, 'b'),
    (3, 1, 2, 20, 'c'),
    (4, 2, 1, 50, 'd'),
    (5, 2, 1, 40, 'e'),
    (6, NULL, 1, 15, 'n1'),
    (7, NULL, 1, 25, 'n2'),
    (8, 3, NULL, 5, 'x'),
    (9, 3, NULL, 15, 'y');

-- Basic DISTINCT ON with deterministic tie-breaking and NULLS ordering
SELECT DISTINCT ON (grp) grp, id, score
  FROM pg_don_tbl
  ORDER BY grp ASC NULLS LAST, score DESC, id ASC;

SELECT DISTINCT ON (grp) grp, id, score
  FROM pg_don_tbl
  ORDER BY grp DESC NULLS FIRST, score ASC, id ASC;

-- Multi-column DISTINCT ON with permuted ORDER BY prefix
SELECT DISTINCT ON (sub, grp) grp, sub, id, score
  FROM pg_don_tbl
  ORDER BY grp ASC NULLS LAST, sub ASC NULLS LAST, score DESC, id ASC;

-- Duplicate ORDER BY target after tie-breaker and duplicate DISTINCT ON keys
SELECT DISTINCT ON (grp) grp, id
  FROM pg_don_tbl
  ORDER BY grp ASC NULLS LAST, score DESC, grp;

SELECT DISTINCT ON (grp, grp) grp, id
  FROM pg_don_tbl
  ORDER BY grp ASC NULLS LAST, id ASC;

-- Expressions, output aliases, and ordinals in DISTINCT ON
SELECT DISTINCT ON (1) COALESCE(grp, -1) AS g, id
  FROM pg_don_tbl
  ORDER BY g ASC, id DESC;

SELECT DISTINCT ON (grp % 2) grp % 2 AS parity, id, score
  FROM pg_don_tbl
  WHERE grp IS NOT NULL
  ORDER BY grp % 2 ASC, score DESC, id ASC;

-- LIMIT and OFFSET apply after DISTINCT ON
SELECT DISTINCT ON (grp) grp, id
  FROM pg_don_tbl
  ORDER BY grp ASC NULLS LAST, score DESC, id ASC
  LIMIT 2 OFFSET 1;

SELECT DISTINCT ON (grp) grp, id
  FROM pg_don_tbl
  ORDER BY grp ASC NULLS LAST, id ASC
  LIMIT 0;

-- Empty result set
SELECT DISTINCT ON (grp) grp, id
  FROM pg_don_tbl
  WHERE id < 0
  ORDER BY grp, id;

-- Combined with GROUP BY / HAVING, CTEs, derived tables, and window functions
SELECT DISTINCT ON (grp) grp, sub, SUM(score) AS tot
  FROM pg_don_tbl
  GROUP BY grp, sub
  ORDER BY grp ASC NULLS LAST, SUM(score) DESC, sub ASC NULLS LAST;

WITH ranked AS (
    SELECT grp, id, score, ROW_NUMBER() OVER (PARTITION BY grp ORDER BY score DESC, id ASC) AS rn
      FROM pg_don_tbl
)
SELECT DISTINCT ON (grp) grp, id, rn
  FROM ranked
  ORDER BY grp ASC NULLS LAST, rn ASC;

SELECT DISTINCT ON (r) RANK() OVER (PARTITION BY grp ORDER BY score DESC) AS r, id
  FROM pg_don_tbl
  WHERE grp IS NOT NULL
  ORDER BY r ASC, id ASC;

-- Subquery expressions in DISTINCT ON matched against ORDER BY and SELECT aliases
DROP TABLE IF EXISTS pg_don_sub;
CREATE TABLE pg_don_sub (id BIGINT PRIMARY KEY, parent_id BIGINT, val BIGINT);
INSERT INTO pg_don_sub VALUES (1, 1, 50), (2, 1, 80), (3, 2, 90), (4, 3, 30), (5, 4, 70), (6, 5, 20);

SELECT DISTINCT ON ((SELECT 1)) grp, id FROM pg_don_tbl ORDER BY (SELECT 1), id;
SELECT DISTINCT ON ((SELECT MAX(s.val) FROM pg_don_sub s WHERE s.parent_id = t.id)) t.id, t.grp
  FROM pg_don_tbl t
  ORDER BY (SELECT MAX(s.val) FROM pg_don_sub s WHERE s.parent_id = t.id) ASC NULLS LAST, t.id;
SELECT DISTINCT ON (EXISTS (SELECT 1 FROM pg_don_sub s WHERE s.parent_id = t.id)) t.id, t.grp
  FROM pg_don_tbl t
  ORDER BY EXISTS (SELECT 1 FROM pg_don_sub s WHERE s.parent_id = t.id), t.id;
SELECT DISTINCT ON (t.id IN (SELECT s.parent_id FROM pg_don_sub s WHERE s.val > 50)) t.id, t.grp
  FROM pg_don_tbl t
  ORDER BY t.id IN (SELECT s.parent_id FROM pg_don_sub s WHERE s.val > 50), t.id;
SELECT DISTINCT ON ((t.id, t.grp) IN (SELECT s.parent_id, 1 FROM pg_don_sub s)) t.id
  FROM pg_don_tbl t
  ORDER BY (t.id, t.grp) IN (SELECT s.parent_id, 1 FROM pg_don_sub s), t.id;
SELECT DISTINCT ON ((SELECT MAX(s.val) FROM pg_don_sub s WHERE s.parent_id = t.id))
  (SELECT MAX(s.val) FROM pg_don_sub s WHERE s.parent_id = t.id) AS mv, t.id
  FROM pg_don_tbl t
  ORDER BY mv ASC NULLS LAST, t.id;
DROP TABLE pg_don_sub;

-- Targetlist slot identity controls (first matching projection slot & duplicate alias name)
SELECT DISTINCT ON (x) grp + 1 AS x, grp + 1 AS y, id
  FROM pg_don_tbl
  WHERE grp IS NOT NULL
  ORDER BY grp + 1, id;
SELECT DISTINCT ON (x) grp AS x, grp AS x, id
  FROM pg_don_tbl
  WHERE grp IS NOT NULL
  ORDER BY x, id;

-- Tie-keyed ORDER BY + FETCH FIRST WITH TIES over DISTINCT ON results
-- @tie-keys=1
SELECT score, grp, id
  FROM (
    SELECT DISTINCT ON (grp, sub) grp, sub, score, id
      FROM pg_don_tbl
      WHERE grp IS NOT NULL
      ORDER BY grp, sub, score DESC, id ASC
  ) AS top_sub
  ORDER BY score DESC
  FETCH FIRST 2 ROWS WITH TIES;

-- SQLSTATE error parity against PostgreSQL
-- @sqlstate
SELECT DISTINCT ON (grp) grp, id FROM pg_don_tbl ORDER BY id;
-- @sqlstate
SELECT DISTINCT ON (grp, sub) grp, sub, id FROM pg_don_tbl ORDER BY grp, score, sub;
-- @sqlstate
SELECT DISTINCT ON (x) grp AS x, grp AS y, id FROM pg_don_tbl ORDER BY y, id;
-- @sqlstate
SELECT DISTINCT ON (1) grp AS x, grp AS y, id FROM pg_don_tbl ORDER BY 2, id;
-- @sqlstate
SELECT DISTINCT ON (grp) grp AS x, grp AS y, id FROM pg_don_tbl ORDER BY y, id;
-- @sqlstate
SELECT DISTINCT ON (grp + 1) grp + 1 AS x, grp + 1 AS y, id FROM pg_don_tbl ORDER BY y, id;
-- @sqlstate
SELECT DISTINCT ON (y) grp + 1 AS x, grp + 1 AS y, id FROM pg_don_tbl ORDER BY grp + 1, id;
-- @sqlstate
SELECT DISTINCT ON (0) grp FROM pg_don_tbl;
-- @sqlstate
SELECT DISTINCT ON (-1) grp FROM pg_don_tbl;
-- @sqlstate
SELECT DISTINCT ON (99) grp FROM pg_don_tbl;
-- @sqlstate
SELECT DISTINCT ON ('1') grp FROM pg_don_tbl;
-- @sqlstate
SELECT DISTINCT ON () grp FROM pg_don_tbl;
-- @sqlstate
SELECT DISTINCT ON (grp) grp FROM pg_don_tbl ORDER BY grp FOR UPDATE;
-- @sqlstate
SELECT DISTINCT ON (grp) grp FROM pg_don_tbl ORDER BY grp FOR SHARE;

DROP TABLE pg_don_tbl;
