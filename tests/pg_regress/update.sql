-- Adapted from PostgreSQL pg_regress: refs/postgres/src/test/regress/sql/update.sql
-- Covers multi-column UPDATE, self-referencing expressions, DEFAULT assignment, PK updates,
-- UNIQUE/CHECK enforcement on UPDATE, and statement-level atomicity.

-- @skip[planned:IS-0020]: partitioned table row movement on UPDATE
-- @skip[non-goal:trigger]: BEFORE/AFTER UPDATE triggers
-- @skip[non-goal:immutable-primary-key]: UPDATE mutating PRIMARY KEY column (ADR-0005)

DROP TABLE IF EXISTS pg_update_tbl;
DROP TABLE IF EXISTS pg_update_src;
CREATE TABLE pg_update_tbl (
    id BIGINT PRIMARY KEY,
    code TEXT UNIQUE,
    a BIGINT DEFAULT 10,
    b BIGINT,
    c TEXT
);
CREATE TABLE pg_update_src (
    id BIGINT PRIMARY KEY,
    delta BIGINT,
    label TEXT
);

INSERT INTO pg_update_tbl VALUES (1, 'k1', 5, 10, 'one');
INSERT INTO pg_update_tbl VALUES (2, 'k2', 10, 15, 'two');
INSERT INTO pg_update_tbl VALUES (3, 'k3', 15, 20, 'three');
INSERT INTO pg_update_tbl VALUES (4, 'k4', NULL, 25, NULL);
INSERT INTO pg_update_src VALUES (2, 7, 'from_two'), (4, 3, 'from_four');

SELECT id, code, a, b, c FROM pg_update_tbl ORDER BY id;

-- Swap/simultaneous column evaluation uses pre-update values of the row
UPDATE pg_update_tbl SET a = b, b = a WHERE id = 1;
SELECT id, code, a, b, c FROM pg_update_tbl WHERE id = 1;

-- DEFAULT keyword in SET
UPDATE pg_update_tbl SET a = DEFAULT, c = 'reset' WHERE id = 4;
SELECT id, code, a, b, c FROM pg_update_tbl ORDER BY id;

-- Arithmetic expression updates with WHERE predicate
UPDATE pg_update_tbl SET b = b + 100, c = UPPER(c) WHERE a >= 10;
SELECT id, code, a, b, c FROM pg_update_tbl ORDER BY id;

-- Update affecting 0 rows succeeds cleanly
UPDATE pg_update_tbl SET b = -1 WHERE id = 999;
SELECT id, code, a, b, c FROM pg_update_tbl ORDER BY id;

-- UNIQUE key update (non-conflicting)
UPDATE pg_update_tbl SET code = 'k10' WHERE id = 1;
SELECT id, code, a, b, c FROM pg_update_tbl ORDER BY id;

-- UNIQUE key update colliding with existing key must fail with 23505 and leave table unchanged
-- @sqlstate
UPDATE pg_update_tbl SET code = 'k2' WHERE id = 1;
SELECT id, code, a, b, c FROM pg_update_tbl ORDER BY id;

-- Statement-level atomicity: division by zero mid-update rolls back all rows
-- @sqlstate
UPDATE pg_update_tbl SET b = 100 / (id - 3);
SELECT id, code, a, b, c FROM pg_update_tbl ORDER BY id;

-- Subqueries in UPDATE ... SET (uncorrelated, self-referencing snapshot, and cardinality error)
UPDATE pg_update_tbl SET a = (SELECT MAX(b) FROM pg_update_tbl), c = (SELECT c FROM pg_update_tbl WHERE id = 1) WHERE id >= 3;
SELECT id, code, a, b, c FROM pg_update_tbl ORDER BY id;

-- @sqlstate
UPDATE pg_update_tbl SET b = (SELECT b FROM pg_update_tbl) WHERE id = 1;
SELECT id, code, a, b, c FROM pg_update_tbl ORDER BY id;

-- UPDATE ... FROM and multi-column SET (a, b) = (...)
UPDATE pg_update_tbl AS t
  SET (a, c) = (t.a + s.delta, s.label)
  FROM pg_update_src AS s
  WHERE t.id = s.id;
SELECT id, code, a, b, c FROM pg_update_tbl ORDER BY id;

DROP TABLE pg_update_src;
DROP TABLE pg_update_tbl;
