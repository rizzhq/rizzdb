-- Live differential tests against PostgreSQL 19 for:
-- 1. BEGIN READ ONLY / START TRANSACTION READ ONLY / SET TRANSACTION READ ONLY|READ WRITE /
--    default_transaction_read_only / SET SESSION CHARACTERISTICS / transaction_read_only GUC
-- 2. CREATE TABLE [IF NOT EXISTS] ... [(cols)] AS <select> [WITH [NO] DATA]
-- 3. Migration-grade ALTER TABLE (RENAME TO/COLUMN/CONSTRAINT, SET/DROP DEFAULT,
--    SET/DROP NOT NULL, ALTER COLUMN TYPE [USING], ADD/DROP/VALIDATE CONSTRAINT
--    for CHECK/FOREIGN KEY/UNIQUE/PRIMARY KEY including NOT VALID, ADD COLUMN with
--    DEFAULT/SERIAL/IDENTITY/inline constraints, multi-action atomicity).

DROP TABLE IF EXISTS ro_empty;
DROP TABLE IF EXISTS ro_items;
DROP SEQUENCE IF EXISTS ro_seq;

CREATE SEQUENCE ro_seq START 1;
CREATE TABLE ro_items (id INT PRIMARY KEY, v TEXT);
CREATE TABLE ro_empty (id INT PRIMARY KEY, v TEXT);
INSERT INTO ro_items VALUES (1, 'a'), (2, 'b');

-- ============================================================================
-- 1. READ ONLY transactions & GUCs
-- ============================================================================

SHOW transaction_read_only;
SHOW default_transaction_read_only;
SELECT current_setting('transaction_read_only'), current_setting('default_transaction_read_only');

-- Prime sequence currval/lastval before entering READ ONLY.
SELECT nextval('ro_seq');

-- @tx
BEGIN READ ONLY;
SHOW transaction_read_only;
SELECT current_setting('transaction_read_only');
SELECT id, v FROM ro_items ORDER BY id;
SELECT currval('ro_seq'), lastval();

-- @sqlstate
SAVEPOINT sp_ro;
-- @sqlstate
INSERT INTO ro_items VALUES (3, 'c');
ROLLBACK TO SAVEPOINT sp_ro;

-- @sqlstate
UPDATE ro_items SET v = 'x' WHERE id = 1;
ROLLBACK TO SAVEPOINT sp_ro;

-- @sqlstate
DELETE FROM ro_items WHERE id = 1;
ROLLBACK TO SAVEPOINT sp_ro;

-- Zero-row table writes and locking SELECT must still fail with 25006.
-- @sqlstate
UPDATE ro_empty SET v = 'x';
ROLLBACK TO SAVEPOINT sp_ro;

-- @sqlstate
DELETE FROM ro_empty;
ROLLBACK TO SAVEPOINT sp_ro;

-- @sqlstate
SELECT id FROM ro_empty FOR UPDATE;
ROLLBACK TO SAVEPOINT sp_ro;

-- @sqlstate
SELECT id FROM ro_items FOR UPDATE;
ROLLBACK TO SAVEPOINT sp_ro;

-- @sqlstate
TRUNCATE ro_empty;
ROLLBACK TO SAVEPOINT sp_ro;

-- @sqlstate
CREATE TABLE ro_blocked (id INT);
ROLLBACK TO SAVEPOINT sp_ro;

-- @sqlstate
ALTER TABLE ro_items ADD COLUMN z INT;
ROLLBACK TO SAVEPOINT sp_ro;

-- @sqlstate
DROP TABLE ro_empty;
ROLLBACK TO SAVEPOINT sp_ro;

-- @sqlstate
SELECT nextval('ro_seq');
ROLLBACK TO SAVEPOINT sp_ro;

-- @sqlstate
SELECT setval('ro_seq', 10);
ROLLBACK TO SAVEPOINT sp_ro;

COMMIT;
-- @end_tx

SHOW transaction_read_only;

-- START TRANSACTION READ ONLY
-- @tx
START TRANSACTION READ ONLY;
SHOW transaction_read_only;
SELECT count(*) FROM ro_items;
COMMIT;
-- @end_tx

-- SET TRANSACTION READ ONLY before first query vs after first query (25001)
-- @tx
BEGIN;
SET TRANSACTION READ ONLY;
SHOW transaction_read_only;
SAVEPOINT sp_set;
-- @sqlstate
INSERT INTO ro_items VALUES (9, 'nope');
ROLLBACK TO SAVEPOINT sp_set;
COMMIT;
-- @end_tx

-- RW -> RO is allowed even after a query; subsequent writes fail with 25006.
-- @tx
BEGIN;
SELECT count(*) FROM ro_items;
SET TRANSACTION READ ONLY;
SHOW transaction_read_only;
SAVEPOINT sp_after_q;
-- @sqlstate
INSERT INTO ro_items VALUES (11, 'blocked_after_ro');
ROLLBACK TO SAVEPOINT sp_after_q;
ROLLBACK;
-- @end_tx

-- RO -> RW after a query fails with 25001.
-- @tx
BEGIN READ ONLY;
SELECT count(*) FROM ro_items;
-- @sqlstate
SET TRANSACTION READ WRITE;
ROLLBACK;
-- @end_tx

-- default_transaction_read_only and BEGIN READ WRITE override
-- @tx
SET default_transaction_read_only = on;
SHOW default_transaction_read_only;
SHOW transaction_read_only;
SELECT count(*) FROM ro_items;
-- @sqlstate
INSERT INTO ro_items VALUES (10, 'blocked_autocommit');

BEGIN READ WRITE;
SHOW transaction_read_only;
INSERT INTO ro_items VALUES (3, 'override_ok');
COMMIT;

SET SESSION CHARACTERISTICS AS TRANSACTION READ WRITE;
SHOW default_transaction_read_only;
SHOW transaction_read_only;
-- @end_tx

SELECT id, v FROM ro_items ORDER BY id;

-- ============================================================================
-- 2. CREATE TABLE AS (CTAS)
-- ============================================================================

DROP TABLE IF EXISTS ctas_basic;
DROP TABLE IF EXISTS ctas_cols;
DROP TABLE IF EXISTS ctas_partial_cols;
DROP TABLE IF EXISTS ctas_nodata;
DROP TABLE IF EXISTS ctas_cte;
DROP TABLE IF EXISTS ctas_paren;

CREATE TABLE ctas_basic AS
SELECT id, v, id * 10 AS scaled FROM ro_items ORDER BY id;
SELECT id, v, scaled FROM ctas_basic ORDER BY id;

-- CTAS columns are nullable by default.
INSERT INTO ctas_basic VALUES (NULL, NULL, NULL);
SELECT count(*) FROM ctas_basic WHERE id IS NULL;

-- Explicit column list (full & partial override).
CREATE TABLE ctas_cols (k, label, score) AS
SELECT id, v, id * 2 FROM ro_items;
SELECT k, label, score FROM ctas_cols ORDER BY k;

CREATE TABLE ctas_partial_cols (k) AS
SELECT id, v FROM ro_items;
SELECT k, v FROM ctas_partial_cols ORDER BY k;

-- WITH NO DATA creates empty table with inferred schema.
CREATE TABLE ctas_nodata AS
SELECT id, v FROM ro_items WITH NO DATA;
SELECT count(*) FROM ctas_nodata;
INSERT INTO ctas_nodata VALUES (42, 'inserted');
SELECT id, v FROM ctas_nodata;

-- WITH CTE and parenthesized SELECT.
CREATE TABLE ctas_cte AS
WITH doubled AS (SELECT id, id * 2 AS d FROM ro_items)
SELECT id, d FROM doubled WHERE d > 2;
SELECT id, d FROM ctas_cte ORDER BY id;

CREATE TABLE ctas_paren (a, b) AS (SELECT id, v FROM ro_items WHERE id <= 2);
SELECT a, b FROM ctas_paren ORDER BY a;

-- IF NOT EXISTS short-circuits without evaluating the query.
CREATE TABLE IF NOT EXISTS ctas_basic AS SELECT 1 / 0 AS boom;
SELECT count(*) FROM ctas_basic;

-- Error cases: duplicate target table, too many column names, duplicate column names.
-- @sqlstate
CREATE TABLE ctas_basic AS SELECT 1 AS x;
-- @sqlstate
CREATE TABLE ctas_too_many (a, b, c) AS SELECT 1, 2;
-- @sqlstate
CREATE TABLE ctas_dup (a, a) AS SELECT 1, 2;

-- ============================================================================
-- 3. Migration-grade ALTER TABLE
-- ============================================================================

DROP VIEW IF EXISTS mig_view;
DROP TABLE IF EXISTS mig_child;
DROP TABLE IF EXISTS mig_parent;
DROP TABLE IF EXISTS mig_renamed;
DROP TABLE IF EXISTS mig_empty;
DROP TABLE IF EXISTS mig_t;

-- IF EXISTS on missing table is a no-op.
ALTER TABLE IF EXISTS mig_does_not_exist ADD COLUMN x INT;

CREATE TABLE mig_t (
    id INT,
    name VARCHAR(20),
    score INT DEFAULT 10
);
INSERT INTO mig_t VALUES (1, 'alice', 50), (2, 'bob', 20);

-- ONLY keyword accepted; SET DEFAULT & DROP DEFAULT.
ALTER TABLE ONLY mig_t ALTER COLUMN score SET DEFAULT 99;
INSERT INTO mig_t (id, name) VALUES (3, 'carol');
SELECT id, name, score FROM mig_t ORDER BY id;

ALTER TABLE mig_t ALTER COLUMN score DROP DEFAULT;
INSERT INTO mig_t (id, name) VALUES (4, 'dave');
SELECT id, name, score FROM mig_t ORDER BY id;

-- SET NOT NULL fails when NULLs exist, succeeds after backfill.
-- @sqlstate
ALTER TABLE mig_t ALTER COLUMN score SET NOT NULL;
UPDATE mig_t SET score = 0 WHERE score IS NULL;
ALTER TABLE mig_t ALTER COLUMN score SET NOT NULL;
-- @sqlstate
INSERT INTO mig_t (id, name) VALUES (5, 'eve');

-- DROP NOT NULL allows NULLs again.
ALTER TABLE mig_t ALTER COLUMN score DROP NOT NULL;
INSERT INTO mig_t (id, name) VALUES (5, 'eve');
UPDATE mig_t SET score = 5 WHERE id = 5;
SELECT id, name, score FROM mig_t ORDER BY id;

-- ADD PRIMARY KEY & DROP NOT NULL rejection on PK.
INSERT INTO mig_t VALUES (NULL, 'bad', 1);
-- @sqlstate
ALTER TABLE mig_t ADD CONSTRAINT mig_t_pk PRIMARY KEY (id);
DELETE FROM mig_t WHERE id IS NULL;
ALTER TABLE mig_t ADD CONSTRAINT mig_t_pk PRIMARY KEY (id);
-- @sqlstate
ALTER TABLE mig_t ALTER COLUMN id DROP NOT NULL;

-- ADD UNIQUE (fails on duplicates, succeeds after dedup).
INSERT INTO mig_t VALUES (6, 'alice', 10);
-- @sqlstate
ALTER TABLE mig_t ADD CONSTRAINT mig_t_name_uq UNIQUE (name);
DELETE FROM mig_t WHERE id = 6;
ALTER TABLE mig_t ADD CONSTRAINT mig_t_name_uq UNIQUE (name);
-- @sqlstate
INSERT INTO mig_t VALUES (7, 'alice', 10);

-- ADD CHECK (valid vs NOT VALID + VALIDATE CONSTRAINT + pg_constraint.convalidated).
UPDATE mig_t SET score = -5 WHERE id = 4;
-- @sqlstate
ALTER TABLE mig_t ADD CONSTRAINT mig_score_pos CHECK (score >= 0);

ALTER TABLE mig_t ADD CONSTRAINT mig_score_pos CHECK (score >= 0) NOT VALID;
SELECT conname, convalidated FROM pg_catalog.pg_constraint
WHERE conname = 'mig_score_pos';

-- New violating insert still rejected even while NOT VALID.
-- @sqlstate
INSERT INTO mig_t VALUES (8, 'frank', -1);

-- VALIDATE fails while bad row exists, succeeds after fixing it.
-- @sqlstate
ALTER TABLE mig_t VALIDATE CONSTRAINT mig_score_pos;
UPDATE mig_t SET score = 15 WHERE id = 4;
ALTER TABLE mig_t VALIDATE CONSTRAINT mig_score_pos;
SELECT conname, convalidated FROM pg_catalog.pg_constraint
WHERE conname = 'mig_score_pos';

-- RENAME CONSTRAINT and RENAME COLUMN.
ALTER TABLE mig_t RENAME CONSTRAINT mig_score_pos TO mig_score_nonneg;
SELECT conname, convalidated FROM pg_catalog.pg_constraint
WHERE conname = 'mig_score_nonneg';

ALTER TABLE mig_t RENAME COLUMN score TO points;
SELECT id, name, points FROM mig_t ORDER BY id;

-- ALTER COLUMN TYPE (widening, narrowing, USING, CHECK re-validation, view dependency).
ALTER TABLE mig_t ALTER COLUMN points TYPE BIGINT;
ALTER TABLE mig_t ALTER COLUMN name SET DATA TYPE TEXT;
ALTER TABLE mig_t ALTER COLUMN points TYPE INT USING (points + 1);
SELECT id, name, points FROM mig_t ORDER BY id;

-- Narrowing type failure rolls back cleanly.
-- @sqlstate
ALTER TABLE mig_t ALTER COLUMN name TYPE VARCHAR(3);
SELECT id, name, points FROM mig_t ORDER BY id;

-- View dependency blocks ALTER COLUMN TYPE.
CREATE VIEW mig_view AS SELECT id, name FROM mig_t;
-- @sqlstate
ALTER TABLE mig_t ALTER COLUMN name TYPE VARCHAR(50);
DROP VIEW mig_view;

-- FOREIGN KEY NOT VALID + VALIDATE + DROP CONSTRAINT CASCADE/RESTRICT.
CREATE TABLE mig_parent (pid INT PRIMARY KEY, tag TEXT);
INSERT INTO mig_parent VALUES (1, 'p1'), (2, 'p2');
CREATE TABLE mig_child (cid INT PRIMARY KEY, pid INT);
INSERT INTO mig_child VALUES (10, 1), (20, 999);

-- @sqlstate
ALTER TABLE mig_child ADD CONSTRAINT mig_child_fk FOREIGN KEY (pid) REFERENCES mig_parent(pid);

ALTER TABLE mig_child ADD CONSTRAINT mig_child_fk FOREIGN KEY (pid) REFERENCES mig_parent(pid) NOT VALID;
SELECT conname, convalidated FROM pg_catalog.pg_constraint
WHERE conname = 'mig_child_fk';

-- New orphan insert fails immediately.
-- @sqlstate
INSERT INTO mig_child VALUES (30, 888);

-- VALIDATE fails until orphan is fixed.
-- @sqlstate
ALTER TABLE mig_child VALIDATE CONSTRAINT mig_child_fk;
UPDATE mig_child SET pid = 2 WHERE cid = 20;
ALTER TABLE mig_child VALIDATE CONSTRAINT mig_child_fk;
SELECT conname, convalidated FROM pg_catalog.pg_constraint
WHERE conname = 'mig_child_fk';

-- Incompatible FK type change rejected.
-- @sqlstate
ALTER TABLE mig_child ALTER COLUMN pid TYPE TEXT USING pid::text;

-- DROP PRIMARY KEY on parent blocked without CASCADE while child FK references it.
-- @sqlstate
ALTER TABLE mig_parent DROP CONSTRAINT mig_parent_pkey;
ALTER TABLE mig_parent DROP CONSTRAINT mig_parent_pkey CASCADE;
-- Child FK was dropped by CASCADE, so orphan insert now succeeds.
INSERT INTO mig_child VALUES (40, 777);
SELECT cid, pid FROM mig_child ORDER BY cid;

-- ADD COLUMN: empty table NOT NULL without default vs non-empty table, DEFAULT, SERIAL, IDENTITY.
CREATE TABLE mig_empty (id INT PRIMARY KEY);
ALTER TABLE mig_empty ADD COLUMN req TEXT NOT NULL;
-- Omitting req on INSERT must fail 23502 (must not silently insert a placeholder).
-- @sqlstate
INSERT INTO mig_empty (id) VALUES (1);
INSERT INTO mig_empty (id, req) VALUES (1, 'ok');
SELECT id, req FROM mig_empty;

-- Non-empty table: NOT NULL without default fails 23502.
-- @sqlstate
ALTER TABLE mig_empty ADD COLUMN bad_nn INT NOT NULL;

-- Non-empty table: ADD COLUMN IF NOT EXISTS + DEFAULT + SERIAL + IDENTITY + inline CHECK.
ALTER TABLE mig_empty ADD COLUMN IF NOT EXISTS req TEXT;
ALTER TABLE mig_empty ADD COLUMN status TEXT NOT NULL DEFAULT 'active' CHECK (status <> '');
ALTER TABLE mig_empty ADD COLUMN seq_no SERIAL;
ALTER TABLE mig_empty ADD COLUMN ident_no INT GENERATED ALWAYS AS IDENTITY;
INSERT INTO mig_empty (id, req) VALUES (2, 'two');
SELECT id, req, status, seq_no, ident_no FROM mig_empty ORDER BY id;

-- Multi-action ALTER TABLE: atomic rollback when a later action fails.
-- @sqlstate
ALTER TABLE mig_t
    ADD COLUMN note TEXT DEFAULT 'temp',
    ADD CONSTRAINT bad_check CHECK (points > 10000);
-- Verify `note` column was rolled back (selecting it fails).
-- @sqlstate
SELECT note FROM mig_t;

-- Multi-action ALTER TABLE: full success.
ALTER TABLE mig_t
    ADD COLUMN tag TEXT NOT NULL DEFAULT 'v1',
    ALTER COLUMN points SET DEFAULT 42,
    ADD CONSTRAINT mig_tag_nonempty CHECK (tag <> '');
INSERT INTO mig_t (id, name) VALUES (10, 'zoe');
SELECT id, name, points, tag FROM mig_t ORDER BY id;

-- DROP CONSTRAINT IF EXISTS & RENAME TABLE.
ALTER TABLE mig_t DROP CONSTRAINT IF EXISTS no_such_constraint;
ALTER TABLE mig_t DROP CONSTRAINT mig_tag_nonempty;
ALTER TABLE mig_t RENAME TO mig_renamed;
SELECT count(*) FROM mig_renamed;

-- Cleanup
DROP TABLE mig_renamed;
DROP TABLE mig_empty;
DROP TABLE mig_child;
DROP TABLE mig_parent;
DROP TABLE ctas_paren;
DROP TABLE ctas_cte;
DROP TABLE ctas_nodata;
DROP TABLE ctas_partial_cols;
DROP TABLE ctas_cols;
DROP TABLE ctas_basic;
DROP TABLE ro_empty;
DROP TABLE ro_items;
DROP SEQUENCE ro_seq;
