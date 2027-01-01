-- Adapted from PostgreSQL pg_regress (src/test/regress/sql/foreign_key.sql)
-- Covers single & composite foreign keys, NULL match semantics, ON DELETE/ON UPDATE RESTRICT,
-- NO ACTION, CASCADE, SET NULL, self-referencing FKs, and multi-row updates/deletes.

-- @skip[non-goal:deferrable-constraint]: DEFERRABLE / INITIALLY DEFERRED FK checks
-- @skip[non-goal:match-full-partial]: MATCH FULL / MATCH PARTIAL composite FK clauses
-- @skip[non-goal:trigger]: triggers interacting with cascading FK updates/deletes
-- @skip[planned:partitioning]: partitioned foreign key targets and children
-- @skip[non-goal:immutable-primary-key]: UPDATE mutating PRIMARY KEY column (ADR-0005; ON UPDATE tested on UNIQUE parent key)

DROP TABLE IF EXISTS pg_fk_child_restrict;
DROP TABLE IF EXISTS pg_fk_child_cascade;
DROP TABLE IF EXISTS pg_fk_child_setnull;
DROP TABLE IF EXISTS pg_fk_parent;
DROP TABLE IF EXISTS pg_fk_comp_child;
DROP TABLE IF EXISTS pg_fk_comp_parent;
DROP TABLE IF EXISTS pg_fk_self;

-- Single-column parent and children covering RESTRICT, CASCADE, SET NULL
CREATE TABLE pg_fk_parent (id BIGINT PRIMARY KEY, code TEXT UNIQUE);
INSERT INTO pg_fk_parent VALUES (1, 'p1'), (2, 'p2'), (3, 'p3'), (4, 'p4');

CREATE TABLE pg_fk_child_restrict (
    id BIGINT PRIMARY KEY,
    pcode TEXT REFERENCES pg_fk_parent(code) ON DELETE RESTRICT ON UPDATE RESTRICT
);
INSERT INTO pg_fk_child_restrict VALUES (10, 'p1');
INSERT INTO pg_fk_child_restrict VALUES (11, NULL);
-- Missing parent must fail with 23503
-- @sqlstate
INSERT INTO pg_fk_child_restrict VALUES (12, 'missing');
-- Deleting referenced parent with RESTRICT fails with 23001 (PG 19 restrict_violation)
-- @sqlstate
DELETE FROM pg_fk_parent WHERE id = 1;
-- Updating referenced parent UNIQUE key with RESTRICT fails with 23001
-- @sqlstate
UPDATE pg_fk_parent SET code = 'p1_new' WHERE id = 1;
-- Updating child to non-existent parent fails with 23503
-- @sqlstate
UPDATE pg_fk_child_restrict SET pcode = 'nope' WHERE id = 10;
-- Updating child to NULL succeeds
UPDATE pg_fk_child_restrict SET pcode = NULL WHERE id = 10;
-- Now parent 1 can be deleted
DELETE FROM pg_fk_parent WHERE id = 1;
SELECT id, code FROM pg_fk_parent ORDER BY id;

-- Default / explicit NO ACTION fails with 23503 (distinct from RESTRICT 23001 in PG 19)
CREATE TABLE pg_fk_child_noaction (
    id BIGINT PRIMARY KEY,
    pcode TEXT REFERENCES pg_fk_parent(code) ON DELETE NO ACTION ON UPDATE NO ACTION
);
INSERT INTO pg_fk_child_noaction VALUES (10, 'p2');
-- @sqlstate
DELETE FROM pg_fk_parent WHERE id = 2;
-- @sqlstate
UPDATE pg_fk_parent SET code = 'p2_new' WHERE id = 2;
DROP TABLE pg_fk_child_noaction;

-- ON DELETE CASCADE and ON UPDATE CASCADE
CREATE TABLE pg_fk_child_cascade (
    id BIGINT PRIMARY KEY,
    pcode TEXT REFERENCES pg_fk_parent(code) ON DELETE CASCADE ON UPDATE CASCADE
);
INSERT INTO pg_fk_child_cascade VALUES (20, 'p2'), (21, 'p2'), (22, 'p3'), (23, NULL);
UPDATE pg_fk_parent SET code = 'p2_new' WHERE id = 2;
SELECT id, pcode FROM pg_fk_child_cascade ORDER BY id;
DELETE FROM pg_fk_parent WHERE id = 2;
SELECT id, pcode FROM pg_fk_child_cascade ORDER BY id;

-- ON DELETE SET NULL and ON UPDATE SET NULL
CREATE TABLE pg_fk_child_setnull (
    id BIGINT PRIMARY KEY,
    pcode TEXT REFERENCES pg_fk_parent(code) ON DELETE SET NULL ON UPDATE SET NULL
);
INSERT INTO pg_fk_child_setnull VALUES (30, 'p3'), (31, 'p4');
UPDATE pg_fk_parent SET code = 'p3_new' WHERE id = 3;
SELECT id, pcode FROM pg_fk_child_setnull ORDER BY id;
DELETE FROM pg_fk_parent WHERE id = 4;
SELECT id, pcode FROM pg_fk_child_setnull ORDER BY id;

-- Composite foreign key + MATCH SIMPLE NULL semantics
CREATE TABLE pg_fk_comp_parent (
    a BIGINT,
    b BIGINT,
    v TEXT,
    PRIMARY KEY (a, b)
);
CREATE TABLE pg_fk_comp_child (
    id BIGINT PRIMARY KEY,
    a BIGINT,
    b BIGINT,
    FOREIGN KEY (a, b) REFERENCES pg_fk_comp_parent(a, b) ON DELETE CASCADE
);
INSERT INTO pg_fk_comp_parent VALUES (1, 10, 'x'), (1, 20, 'y');
INSERT INTO pg_fk_comp_child VALUES (1, 1, 10);
-- Under MATCH SIMPLE, if any referencing column is NULL, FK check passes
INSERT INTO pg_fk_comp_child VALUES (2, 1, NULL);
INSERT INTO pg_fk_comp_child VALUES (3, NULL, 999);
-- Non-NULL pair that does not exist must fail with 23503
-- @sqlstate
INSERT INTO pg_fk_comp_child VALUES (4, 1, 30);
DELETE FROM pg_fk_comp_parent WHERE a = 1 AND b = 10;
SELECT id, a, b FROM pg_fk_comp_child ORDER BY id;

-- Self-referencing foreign key
CREATE TABLE pg_fk_self (
    id BIGINT PRIMARY KEY,
    parent_id BIGINT REFERENCES pg_fk_self(id) ON DELETE RESTRICT
);
INSERT INTO pg_fk_self VALUES (1, NULL);
INSERT INTO pg_fk_self VALUES (2, 1);
-- @sqlstate
INSERT INTO pg_fk_self VALUES (3, 99);
-- @sqlstate
DELETE FROM pg_fk_self WHERE id = 1;
DELETE FROM pg_fk_self WHERE id = 2;
DELETE FROM pg_fk_self WHERE id = 1;
SELECT id, parent_id FROM pg_fk_self ORDER BY id;

-- DROP INDEX [IF EXISTS] ... [CASCADE | RESTRICT] with dependent foreign keys
CREATE TABLE pg_fk_idx_parent (id BIGINT PRIMARY KEY, code BIGINT NOT NULL);
CREATE UNIQUE INDEX pg_fk_idx_parent_code ON pg_fk_idx_parent (code);
CREATE TABLE pg_fk_idx_child (id BIGINT PRIMARY KEY, p_code BIGINT REFERENCES pg_fk_idx_parent(code));
INSERT INTO pg_fk_idx_parent VALUES (1, 100);
INSERT INTO pg_fk_idx_child VALUES (1, 100);
-- @error
DROP INDEX pg_fk_idx_parent_code;
-- @error
DROP INDEX pg_fk_idx_parent_code RESTRICT;
DROP INDEX pg_fk_idx_parent_code CASCADE;
INSERT INTO pg_fk_idx_child VALUES (2, 999);
SELECT id, p_code FROM pg_fk_idx_child ORDER BY id;
DROP INDEX IF EXISTS pg_fk_idx_nonexistent CASCADE;
DROP INDEX IF EXISTS pg_fk_idx_nonexistent RESTRICT;
DROP TABLE pg_fk_idx_child;
DROP TABLE pg_fk_idx_parent;

DROP TABLE pg_fk_self;
DROP TABLE pg_fk_comp_child;
DROP TABLE pg_fk_comp_parent;
DROP TABLE pg_fk_child_setnull;
DROP TABLE pg_fk_child_cascade;
DROP TABLE pg_fk_child_restrict;
DROP TABLE pg_fk_parent;
