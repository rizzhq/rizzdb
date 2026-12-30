-- Live differential tests against PostgreSQL 19 for:
-- 1. Aliased DELETE / UPDATE (DELETE FROM t [AS] a, UPDATE t [AS] a, ONLY)
-- 2. UPDATE ... FROM (multi-table, JOIN/LEFT/RIGHT/NATURAL, self-join, derived,
--    WITH/WITH RECURSIVE, 1-to-many dedup, RETURNING */qual.*, CHECK/FK, keyless)
-- 3. DELETE ... USING (multi-table, JOIN/NATURAL, self-join, derived, generate_series,
--    WITH/WITH RECURSIVE, 1-to-many dedup, RETURNING */qual.*, FK cascade/restrict, keyless)
-- 4. Multi-column UPDATE SET: (c1, c2) = [ROW](e1, e2) and (c1, c2) = (SELECT ...)

DROP TABLE IF EXISTS jd_child;
DROP TABLE IF EXISTS jd_parent;
DROP TABLE IF EXISTS jd_keyless;
DROP TABLE IF EXISTS jd_ident;
DROP TABLE IF EXISTS jd_lookup;
DROP TABLE IF EXISTS jd_src;
DROP TABLE IF EXISTS jd_dst;

CREATE TABLE jd_dst (
    id INT PRIMARY KEY,
    k INT NOT NULL,
    v INT NOT NULL DEFAULT 10,
    tag TEXT DEFAULT 'init',
    CHECK (v >= 0)
);

CREATE TABLE jd_src (
    id INT PRIMARY KEY,
    k INT NOT NULL,
    delta INT NOT NULL,
    label TEXT
);

CREATE TABLE jd_lookup (
    k INT PRIMARY KEY,
    bonus INT NOT NULL,
    note TEXT
);

INSERT INTO jd_dst VALUES
    (1, 10, 100, 'a'),
    (2, 20, 200, 'b'),
    (3, 20, 300, 'c'),
    (4, 30, 400, 'd'),
    (5, 40, 500, 'e');

INSERT INTO jd_src VALUES
    (1, 10, 5, 's1'),
    (2, 20, 15, 's2'),
    (4, 30, 25, 's4');

INSERT INTO jd_lookup VALUES
    (10, 1, 'L10'),
    (20, 2, 'L20'),
    (30, 3, 'L30');

-- ============================================================================
-- 1. Aliased UPDATE and DELETE (+ ONLY)
-- ============================================================================

UPDATE jd_dst AS d SET v = d.v + 1 WHERE d.id = 1 RETURNING d.id, d.v, d.tag;
UPDATE ONLY jd_dst d SET tag = d.tag || '!' WHERE d.id = 1 RETURNING d.*;

-- Bare table name is hidden once an alias is declared (SQLSTATE 42P01).
-- @sqlstate
UPDATE jd_dst AS d SET v = jd_dst.v + 1 WHERE d.id = 1;
-- @sqlstate
UPDATE jd_dst AS d SET v = d.v + 1 WHERE jd_dst.id = 1;
-- @sqlstate
UPDATE jd_dst AS d SET v = d.v + 1 WHERE d.id = 1 RETURNING jd_dst.id;

-- Aliased DELETE
INSERT INTO jd_dst VALUES (99, 99, 999, 'tmp');
-- @sqlstate
DELETE FROM jd_dst AS d WHERE jd_dst.id = 99;
-- @sqlstate
DELETE FROM jd_dst AS d WHERE d.id = 99 RETURNING jd_dst.id;
DELETE FROM ONLY jd_dst d WHERE d.id = 99 RETURNING d.id, d.v;
SELECT id, v, tag FROM jd_dst ORDER BY id;

-- ============================================================================
-- 2. UPDATE ... FROM (1-to-1, multi-table, JOIN kinds, RETURNING */qual.*)
-- ============================================================================

-- 1-to-1 UPDATE ... FROM with RETURNING post-update target + FROM columns
-- @unordered
UPDATE jd_dst d
SET v = d.v + s.delta, tag = s.label
FROM jd_src s
WHERE d.id = s.id
RETURNING d.id, d.v, d.tag, s.delta, s.label;

-- RETURNING * expands target columns first, then visible FROM columns
-- @unordered
UPDATE jd_dst d
SET v = d.v + 10
FROM jd_src s
WHERE d.id = s.id AND d.id = 2
RETURNING *;

-- RETURNING qual.* on both target and FROM relation
-- @unordered
UPDATE jd_dst d
SET v = d.v + l.bonus
FROM jd_src s
JOIN jd_lookup l ON l.k = s.k
WHERE d.id = s.id AND d.id = 4
RETURNING d.*, l.note;

-- Unknown qualifier in RETURNING qual.* -> 42P01
-- @sqlstate
UPDATE jd_dst d SET v = d.v + 1 FROM jd_src s WHERE d.id = s.id RETURNING nope.*;

-- NATURAL JOIN in FROM must NOT join on target columns (target is outside FROM)
-- @unordered
UPDATE jd_dst d
SET tag = l.note
FROM jd_src s NATURAL JOIN jd_lookup l
WHERE d.id = s.id AND d.id = 1
RETURNING d.id, d.tag, l.bonus;

-- LEFT JOIN in FROM
-- @unordered
UPDATE jd_dst d
SET v = d.v + COALESCE(l.bonus, 0)
FROM jd_src s
LEFT JOIN jd_lookup l ON l.k = s.k AND l.bonus > 1
WHERE d.id = s.id
RETURNING d.id, d.v, l.bonus;

-- RIGHT JOIN in FROM must never NULL-supply the target table
-- @unordered
UPDATE jd_dst d
SET tag = COALESCE(s.label, 'none') || ':' || l.note
FROM jd_src s
RIGHT JOIN jd_lookup l ON l.k = s.k AND s.id = 1
WHERE d.k = l.k
RETURNING d.id, d.tag;

-- Derived subquery in FROM
-- @unordered
UPDATE jd_dst d
SET v = d.v + agg.tot
FROM (SELECT k, SUM(delta) AS tot FROM jd_src GROUP BY k) agg
WHERE d.k = agg.k
RETURNING d.id, d.k, d.v;

-- Leading WITH and WITH RECURSIVE CTEs feeding UPDATE ... FROM
WITH inc AS (
    SELECT id, delta * 2 AS bump FROM jd_src WHERE id <= 2
)
-- @unordered
UPDATE jd_dst d
SET v = d.v + inc.bump
FROM inc
WHERE d.id = inc.id
RETURNING d.id, d.v;

WITH RECURSIVE r(n) AS (
    SELECT 1
    UNION ALL
    SELECT n + 1 FROM r WHERE n < 3
)
-- @unordered
UPDATE jd_dst d
SET v = d.v + r.n
FROM r
WHERE d.id = r.n
RETURNING d.id, d.v;

-- Self-join UPDATE ... FROM: snapshot-clean (must read pre-update values of b)
UPDATE jd_dst SET v = id * 10, tag = 's' || id::TEXT;
-- @unordered
UPDATE jd_dst a
SET v = a.v + b.v
FROM jd_dst b
WHERE a.id = b.id + 1
RETURNING a.id, a.v, b.v AS prev_b;
SELECT id, v FROM jd_dst ORDER BY id;

-- 1-to-many multi-match UPDATE ... FROM: each target row updated at most once (no 21000)
-- Using identical RHS values makes the result deterministic while asserting dedup count = 1.
-- @unordered
UPDATE jd_dst d
SET v = d.v + s.bump
FROM (
    SELECT 1 AS target_id, 7 AS bump
    UNION ALL
    SELECT 1 AS target_id, 7 AS bump
    UNION ALL
    SELECT 1 AS target_id, 7 AS bump
) s
WHERE d.id = s.target_id
RETURNING d.id, d.v;

-- UPDATE ... FROM error cases:
-- Duplicate alias between target and FROM -> 42712
-- @sqlstate
UPDATE jd_dst d SET v = 1 FROM jd_src d WHERE d.id = 1;
-- Ambiguous column in WHERE / SET -> 42702
-- @sqlstate
UPDATE jd_dst SET v = 1 FROM jd_src WHERE id = 1;
-- Target table referenced inside FROM JOIN ON -> 42P01
-- @sqlstate
UPDATE jd_dst d SET v = 1 FROM jd_src s JOIN jd_lookup l ON l.k = d.k WHERE d.id = s.id;
-- CHECK constraint failure rolls back entire UPDATE ... FROM atomically
-- @sqlstate
UPDATE jd_dst d SET v = -5 FROM jd_src s WHERE d.id = s.id;
SELECT id, v FROM jd_dst ORDER BY id;

-- ============================================================================
-- 3. DELETE ... USING
-- ============================================================================

-- Multi-match 1-to-many DELETE ... USING: deletes matching target rows once only
-- @unordered
DELETE FROM jd_dst d
USING (
    SELECT 5 AS tid, 'dup1' AS src
    UNION ALL
    SELECT 5 AS tid, 'dup2' AS src
) u
WHERE d.id = u.tid
RETURNING d.id, d.k;
SELECT id FROM jd_dst ORDER BY id;

-- DELETE ... USING with RETURNING * (target cols first, then USING cols)
INSERT INTO jd_dst VALUES (5, 40, 500, 'e');
-- @unordered
DELETE FROM jd_dst d
USING jd_src s
WHERE d.id = s.id AND d.id = 4
RETURNING *;

-- DELETE ... USING with JOIN + RETURNING qual.*
INSERT INTO jd_dst VALUES (4, 30, 400, 'd');
-- @unordered
DELETE FROM jd_dst d
USING jd_src s JOIN jd_lookup l ON l.k = s.k
WHERE d.id = s.id AND l.bonus = 3
RETURNING d.id, l.note;

-- DELETE ... USING with generate_series
INSERT INTO jd_dst VALUES (4, 30, 400, 'd');
-- @unordered
DELETE FROM jd_dst d
USING generate_series(4, 5) AS g(id)
WHERE d.id = g.id
RETURNING d.id, g.id AS gen_id;
SELECT id FROM jd_dst ORDER BY id;

-- Self-join DELETE ... USING (delete duplicates with higher id for same k)
INSERT INTO jd_dst VALUES (4, 20, 400, 'dup_k20');
-- @unordered
DELETE FROM jd_dst a
USING jd_dst b
WHERE a.k = b.k AND a.id > b.id
RETURNING a.id, a.k;
SELECT id, k FROM jd_dst ORDER BY id;

-- Leading WITH CTE feeding DELETE ... USING
INSERT INTO jd_dst VALUES (10, 100, 1000, 'cte_del');
WITH victim AS (
    SELECT id FROM jd_dst WHERE k >= 100
)
DELETE FROM jd_dst d
USING victim v
WHERE d.id = v.id
RETURNING d.id, d.tag;

-- DELETE ... USING error cases:
-- @sqlstate
DELETE FROM jd_dst d USING jd_src d WHERE d.id = 1;
-- @sqlstate
DELETE FROM jd_dst USING jd_src WHERE id = 1;
-- @sqlstate
DELETE FROM jd_dst d USING jd_src s JOIN jd_lookup l ON l.k = d.k WHERE d.id = s.id;

-- ============================================================================
-- 4. Foreign keys (CASCADE & RESTRICT) with UPDATE ... FROM and DELETE ... USING
-- ============================================================================

CREATE TABLE jd_parent (id INT PRIMARY KEY, code INT UNIQUE NOT NULL, label TEXT);
CREATE TABLE jd_child (
    cid INT PRIMARY KEY,
    pcode INT REFERENCES jd_parent(code) ON UPDATE CASCADE ON DELETE CASCADE
);
INSERT INTO jd_parent VALUES (1, 10, 'p1'), (2, 20, 'p2'), (3, 30, 'p3');
INSERT INTO jd_child VALUES (10, 10), (11, 10), (20, 20);

-- UPDATE ... FROM triggering ON UPDATE CASCADE on a UNIQUE parent column
UPDATE jd_parent p
SET code = m.new_code
FROM (SELECT 10 AS old_code, 101 AS new_code) m
WHERE p.code = m.old_code
RETURNING p.id, p.code, p.label;
SELECT cid, pcode FROM jd_child ORDER BY cid;

-- DELETE ... USING triggering ON DELETE CASCADE
DELETE FROM jd_parent p
USING (SELECT 101 AS drop_code) m
WHERE p.code = m.drop_code
RETURNING p.id, p.code;
SELECT id, code FROM jd_parent ORDER BY id;
SELECT cid, pcode FROM jd_child ORDER BY cid;

-- ============================================================================
-- 5. Keyless tables with identical duplicate rows (RowId propagation)
-- ============================================================================

CREATE TABLE jd_keyless (k INT, v INT);
INSERT INTO jd_keyless VALUES (1, 10), (1, 10), (2, 20), (2, 20), (3, 30);

-- Both identical rows with k = 1 must be updated independently (count = 2)
UPDATE jd_keyless t
SET v = t.v + u.inc
FROM (SELECT 1 AS k, 5 AS inc) u
WHERE t.k = u.k
RETURNING t.k, t.v;
SELECT k, v FROM jd_keyless ORDER BY k, v;

-- Both identical rows with k = 2 must be deleted cleanly even with duplicate USING matches
DELETE FROM jd_keyless t
USING (SELECT 2 AS k UNION ALL SELECT 2 AS k) u
WHERE t.k = u.k
RETURNING t.k, t.v;
SELECT k, v FROM jd_keyless ORDER BY k, v;

-- ============================================================================
-- 6. Multi-column UPDATE SET: (c1, c2) = [ROW](e1, e2) and (c1, c2) = (SELECT ...)
-- ============================================================================

TRUNCATE jd_dst;
INSERT INTO jd_dst VALUES
    (1, 10, 100, 'a'),
    (2, 20, 200, 'b'),
    (3, 30, 300, 'c');

-- Column swap & ROW(...) & DEFAULT in multi-column expression list
UPDATE jd_dst SET (k, v) = (v, k) WHERE id = 1 RETURNING id, k, v, tag;
UPDATE jd_dst SET (v, tag) = ROW(DEFAULT, 'row_lit') WHERE id = 1 RETURNING id, k, v, tag;

-- Parenthesized expression inside multi-column list (not a sub-SELECT)
UPDATE jd_dst SET (k, v) = ((k + 1), (v + 2)) WHERE id = 1 RETURNING id, k, v;

-- Uncorrelated multi-column sub-SELECT
UPDATE jd_dst
SET (v, tag) = (SELECT 777, 'uncorr')
WHERE id = 2
RETURNING id, v, tag;

-- Correlated multi-column sub-SELECT (1 row -> values; 0 rows -> NULLs)
UPDATE jd_dst d
SET (v, tag) = (SELECT s.delta * 10, s.label FROM jd_src s WHERE s.id = d.id)
WHERE d.id IN (1, 2)
RETURNING d.id, d.v, d.tag;

-- 0 rows from multi-column sub-SELECT assigns NULLs to nullable columns
UPDATE jd_dst d
SET (tag) = (SELECT s.label FROM jd_src s WHERE s.id = 9999)
WHERE d.id = 3
RETURNING d.id, d.tag;

-- 0 rows into NOT NULL column -> SQLSTATE 23502
-- @sqlstate
UPDATE jd_dst d
SET (v, tag) = (SELECT s.delta, s.label FROM jd_src s WHERE s.id = 9999)
WHERE d.id = 3;

-- >1 row from multi-column sub-SELECT -> SQLSTATE 21000
-- @sqlstate
UPDATE jd_dst d
SET (v, tag) = (SELECT s.delta, s.label FROM jd_src s)
WHERE d.id = 3;

-- 0 matching target rows: multi-column sub-SELECT must NOT execute/fail with 21000
UPDATE jd_dst d
SET (v, tag) = (SELECT s.delta, s.label FROM jd_src s)
WHERE d.id = 9999;

-- Combined single-column SET + multi-column sub-SELECT + FROM + WITH CTE
WITH extra AS (
    SELECT 10 AS k, 42 AS new_v, 'from_cte' AS new_tag
)
UPDATE jd_dst d
SET k = s.k,
    (v, tag) = (SELECT e.new_v + s.delta, e.new_tag FROM extra e WHERE e.k = s.k)
FROM jd_src s
WHERE d.id = s.id AND d.id = 1
RETURNING d.id, d.k, d.v, d.tag;

-- Multi-column SET error cases:
-- Arity mismatch (expr list & ROW) -> 42601
-- @sqlstate
UPDATE jd_dst SET (k, v) = (1, 2, 3) WHERE id = 1;
-- @sqlstate
UPDATE jd_dst SET (k, v) = ROW(1) WHERE id = 1;
-- Arity mismatch (sub-SELECT) -> 42601
-- @sqlstate
UPDATE jd_dst SET (k, v) = (SELECT 1) WHERE id = 1;
-- Duplicate target column within same multi-column SET -> 42601
-- @sqlstate
UPDATE jd_dst SET (v, v) = (1, 2) WHERE id = 1;
-- Duplicate target column across single + multi-column SET -> 42601
-- @sqlstate
UPDATE jd_dst SET v = 1, (v, tag) = (2, 'x') WHERE id = 1;

-- GENERATED ALWAYS AS IDENTITY rejected in multi-column SET -> 428C9
CREATE TABLE jd_ident (
    id INT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    v INT
);
INSERT INTO jd_ident (v) VALUES (10);
-- @sqlstate
UPDATE jd_ident SET (id, v) = (99, 20) WHERE v = 10;
-- @sqlstate
UPDATE jd_ident SET (id, v) = (SELECT 99, 20) WHERE v = 10;

DROP TABLE jd_ident;
DROP TABLE jd_keyless;
DROP TABLE jd_child;
DROP TABLE jd_parent;
DROP TABLE jd_lookup;
DROP TABLE jd_src;
DROP TABLE jd_dst;
