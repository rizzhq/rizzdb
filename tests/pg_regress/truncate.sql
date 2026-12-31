-- Adapted from PostgreSQL pg_regress: refs/postgres/src/test/regress/sql/truncate.sql
-- Covers TRUNCATE TABLE, constraint/index preservation across truncate, FK enforcement, and re-insert.

-- @skip[non-goal:inherits]: inheritance hierarchies with TRUNCATE ONLY
-- @skip[non-goal:trigger]: ON TRUNCATE triggers

DROP TABLE IF EXISTS pg_trunc_child;
DROP TABLE IF EXISTS pg_trunc_parent;
DROP TABLE IF EXISTS pg_trunc_tbl;

-- Table with CHECK, UNIQUE, and DEFAULT constraints
CREATE TABLE pg_trunc_tbl (
    id BIGINT PRIMARY KEY,
    code TEXT UNIQUE,
    v BIGINT DEFAULT 7 CHECK (v > 0)
);

INSERT INTO pg_trunc_tbl VALUES (1, 'a', 10), (2, 'b', 20);
SELECT id, code, v FROM pg_trunc_tbl ORDER BY id;

TRUNCATE TABLE pg_trunc_tbl;
SELECT COUNT(*) FROM pg_trunc_tbl;

-- Re-inserting previously present PK/UNIQUE keys succeeds, and constraints remain enforced
INSERT INTO pg_trunc_tbl (id, code) VALUES (1, 'a');
-- @sqlstate
INSERT INTO pg_trunc_tbl VALUES (2, 'a', 10);
-- @sqlstate
INSERT INTO pg_trunc_tbl VALUES (3, 'c', -5);
SELECT id, code, v FROM pg_trunc_tbl ORDER BY id;

-- Truncate empty table is a no-op
TRUNCATE TABLE pg_trunc_tbl;
TRUNCATE TABLE pg_trunc_tbl;
SELECT COUNT(*) FROM pg_trunc_tbl;

-- Foreign key enforcement on TRUNCATE child vs parent, multi-table TRUNCATE, and CASCADE
CREATE TABLE pg_trunc_parent (id BIGINT PRIMARY KEY);
CREATE TABLE pg_trunc_child (id BIGINT PRIMARY KEY, pid BIGINT REFERENCES pg_trunc_parent(id));
INSERT INTO pg_trunc_parent VALUES (1), (2);
INSERT INTO pg_trunc_child VALUES (10, 1);

-- TRUNCATE parent RESTRICT fails with 0A000 while referenced by child
-- @sqlstate
TRUNCATE TABLE pg_trunc_parent RESTRICT;

-- Truncating child succeeds; parent still holds rows
TRUNCATE TABLE pg_trunc_child;
SELECT COUNT(*) FROM pg_trunc_child;
SELECT id FROM pg_trunc_parent ORDER BY id;

-- Multi-table TRUNCATE ONLY parent, child succeeds without CASCADE
INSERT INTO pg_trunc_child VALUES (11, 2);
TRUNCATE TABLE ONLY pg_trunc_parent, ONLY pg_trunc_child;
SELECT COUNT(*) FROM pg_trunc_parent;
SELECT COUNT(*) FROM pg_trunc_child;

-- TRUNCATE parent CASCADE empties both parent and referencing child
INSERT INTO pg_trunc_parent VALUES (3);
INSERT INTO pg_trunc_child VALUES (12, 3);
TRUNCATE TABLE pg_trunc_parent CASCADE;
SELECT COUNT(*) FROM pg_trunc_parent;
SELECT COUNT(*) FROM pg_trunc_child;

DROP TABLE pg_trunc_child;
DROP TABLE pg_trunc_parent;
DROP TABLE pg_trunc_tbl;
