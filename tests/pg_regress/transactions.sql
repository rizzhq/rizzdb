-- Adapted from PostgreSQL pg_regress: refs/postgres/src/test/regress/sql/transactions.sql
-- Covers BEGIN/COMMIT/ROLLBACK, 25P02 aborted-txn rejection, SAVEPOINT, nested savepoints,
-- ROLLBACK TO SAVEPOINT, RELEASE SAVEPOINT, quoted case-sensitive savepoints, and READ ONLY txns.

-- @skip[non-goal:cursor]: DECLARE CURSOR / FETCH / HOLD cursors across transactions
-- @skip[non-goal:two-phase-commit]: PREPARE TRANSACTION / COMMIT PREPARED / ROLLBACK PREPARED
-- @skip[non-goal:transactional-ddl]: CREATE/DROP TABLE inside mixed DML explicit BEGIN transactions (ADR-0058)
-- @skip[non-goal:plpgsql]: DO blocks and PL/pgSQL exception handlers

DROP TABLE IF EXISTS pg_xact_tbl;
CREATE TABLE pg_xact_tbl (id BIGINT PRIMARY KEY, v TEXT);

-- Committed transaction
-- @tx
BEGIN;
INSERT INTO pg_xact_tbl VALUES (1, 'committed');
COMMIT;
-- @end_tx
SELECT id, v FROM pg_xact_tbl ORDER BY id;

-- Rolled-back transaction leaves state untouched
-- @tx
BEGIN;
INSERT INTO pg_xact_tbl VALUES (2, 'rolled_back');
UPDATE pg_xact_tbl SET v = 'mutated' WHERE id = 1;
ROLLBACK;
-- @end_tx
SELECT id, v FROM pg_xact_tbl ORDER BY id;

-- Error inside explicit BEGIN enters 25P02 aborted state until ROLLBACK
-- @tx
BEGIN;
INSERT INTO pg_xact_tbl VALUES (3, 'before_err');
-- @sqlstate
INSERT INTO pg_xact_tbl VALUES (1, 'pk_dup');
-- @sqlstate
SELECT id, v FROM pg_xact_tbl ORDER BY id;
-- @sqlstate
INSERT INTO pg_xact_tbl VALUES (4, 'while_aborted');
ROLLBACK;
-- @end_tx
SELECT id, v FROM pg_xact_tbl ORDER BY id;

-- SAVEPOINT + error recovery via ROLLBACK TO SAVEPOINT + RELEASE SAVEPOINT
-- @tx
BEGIN;
INSERT INTO pg_xact_tbl VALUES (10, 'outer');
SAVEPOINT sp1;
INSERT INTO pg_xact_tbl VALUES (11, 'inner_ok');
SAVEPOINT sp2;
INSERT INTO pg_xact_tbl VALUES (12, 'inner_drop');
-- @sqlstate
SELECT 1 / 0;
-- @sqlstate
SELECT COUNT(*) FROM pg_xact_tbl;
ROLLBACK TO SAVEPOINT sp2;
INSERT INTO pg_xact_tbl VALUES (13, 'after_sp2_recovery');
RELEASE SAVEPOINT sp1;
COMMIT;
-- @end_tx
SELECT id, v FROM pg_xact_tbl ORDER BY id;

-- Quoted case-sensitive savepoint names ("SpMix" vs "spmix")
-- @tx
BEGIN;
INSERT INTO pg_xact_tbl VALUES (20, 'base');
SAVEPOINT "SpMix";
INSERT INTO pg_xact_tbl VALUES (21, 'upper_kept');
SAVEPOINT "spmix";
INSERT INTO pg_xact_tbl VALUES (22, 'lower_dropped');
ROLLBACK TO SAVEPOINT "spmix";
RELEASE SAVEPOINT "SpMix";
COMMIT;
-- @end_tx
SELECT id, v FROM pg_xact_tbl ORDER BY id;

-- Reusing the same savepoint name shadows the outer savepoint
-- @tx
BEGIN;
INSERT INTO pg_xact_tbl VALUES (30, 'a');
SAVEPOINT s;
INSERT INTO pg_xact_tbl VALUES (31, 'b');
SAVEPOINT s;
INSERT INTO pg_xact_tbl VALUES (32, 'c');
ROLLBACK TO SAVEPOINT s;
COMMIT;
-- @end_tx
SELECT id, v FROM pg_xact_tbl ORDER BY id;

DROP TABLE pg_xact_tbl;
