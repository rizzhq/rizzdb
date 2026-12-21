-- Adapted from PostgreSQL pg_regress: refs/postgres/src/test/regress/sql/returning.sql
-- Covers INSERT/UPDATE/DELETE ... RETURNING *, expressions, aliases, DEFAULTs, and empty result sets.

-- @skip[non-goal:trigger]: BEFORE/AFTER triggers modifying RETURNING tuples
-- @skip[non-goal:inherits]: RETURNING over table inheritance hierarchies
-- @skip[non-goal:rules]: DO ALSO / DO INSTEAD rewrite rules with RETURNING
-- @skip[non-goal:writable-cte]: RETURNING inside writable CTEs (WITH ... AS (INSERT ... RETURNING *))

DROP TABLE IF EXISTS pg_ret_tbl;
CREATE TABLE pg_ret_tbl (
    id BIGINT PRIMARY KEY,
    f1 BIGINT DEFAULT 10,
    f2 TEXT DEFAULT 'hello',
    f3 BIGINT DEFAULT 42
);

-- Single and multi-row INSERT ... RETURNING
INSERT INTO pg_ret_tbl (id, f1, f2) VALUES (1, 1, 'first') RETURNING id, f1, f2, f3;
INSERT INTO pg_ret_tbl (id, f1, f2) VALUES (2, DEFAULT, 'second'), (3, 30, DEFAULT)
  RETURNING id, f1 + f3 AS total, UPPER(f2) AS up_f2;
INSERT INTO pg_ret_tbl (id) VALUES (4) RETURNING *;

-- UPDATE ... RETURNING (expressions, aliases, 0-row update)
-- @unordered
UPDATE pg_ret_tbl SET f1 = f1 * 2, f2 = f2 || '!' WHERE id <= 2
  RETURNING id, f1, f2, f1 + f3 AS sum_val;

UPDATE pg_ret_tbl SET f1 = 999 WHERE id = 999 RETURNING *;

-- DELETE ... RETURNING (matching rows and 0-row delete)
-- @unordered
DELETE FROM pg_ret_tbl WHERE id IN (2, 4) RETURNING id, f1, f2;
DELETE FROM pg_ret_tbl WHERE id = 999 RETURNING id;

-- Verify remaining committed state
SELECT id, f1, f2, f3 FROM pg_ret_tbl ORDER BY id;

-- RETURNING error atomicity: failing statement returns error and modifies nothing
-- @sqlstate
INSERT INTO pg_ret_tbl (id, f1) VALUES (5, 50), (1, 10) RETURNING id;
SELECT id, f1, f2, f3 FROM pg_ret_tbl ORDER BY id;

-- Correlated subqueries in INSERT / UPDATE / DELETE ... RETURNING
CREATE TABLE pg_ret_lookup (k BIGINT PRIMARY KEY, label TEXT);
INSERT INTO pg_ret_lookup VALUES (1, 'one'), (3, 'three'), (6, 'six');

INSERT INTO pg_ret_tbl (id, f1, f2) VALUES (6, 60, 'sixth')
  RETURNING id, (SELECT label FROM pg_ret_lookup WHERE k = pg_ret_tbl.id) AS lbl;
-- @unordered
UPDATE pg_ret_tbl SET f1 = f1 + 1 WHERE id IN (1, 3)
  RETURNING id, f1, (SELECT label FROM pg_ret_lookup WHERE k = pg_ret_tbl.id) AS lbl;
DELETE FROM pg_ret_tbl WHERE id = 6
  RETURNING id, (SELECT label FROM pg_ret_lookup WHERE k = pg_ret_tbl.id) AS lbl;

DROP TABLE pg_ret_lookup;
DROP TABLE pg_ret_tbl;
