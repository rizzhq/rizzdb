-- Adapted from PostgreSQL pg_regress: refs/postgres/src/test/regress/sql/constraints.sql
-- Covers DEFAULT, NOT NULL, CHECK (including NULL-passing 3VL), PRIMARY KEY, UNIQUE (single &
-- multi-column, NULL handling), ALTER TABLE constraints, and UPDATE/COPY constraint enforcement.

-- @skip[non-goal:inherits]: table inheritance (INHERITS, NO INHERIT constraints)
-- @skip[non-goal:deferrable-constraint]: DEFERRABLE / INITIALLY DEFERRED / SET CONSTRAINTS
-- @skip[non-goal:exclude-constraint]: EXCLUDE USING gist constraints
-- @skip[planned:ISS-0020]: partitioned table constraints
-- @skip[non-goal:system-columns]: CHECK constraints referencing system column tableoid
-- @skip[non-goal:pg17-plus-syntax]: ALTER CONSTRAINT [NOT] ENFORCED and NOT NULL NOT VALID (PG 17/18)

DROP TABLE IF EXISTS pg_default_tbl;
DROP TABLE IF EXISTS pg_check_tbl;
DROP TABLE IF EXISTS pg_unique_tbl;
DROP TABLE IF EXISTS pg_pk_tbl;

-- DEFAULT syntax and evaluation
CREATE TABLE pg_default_tbl (
    id BIGINT PRIMARY KEY,
    i BIGINT DEFAULT 100,
    x TEXT DEFAULT 'inserted tuple',
    y DOUBLE PRECISION DEFAULT 1.5
);

INSERT INTO pg_default_tbl (id) VALUES (1);
INSERT INTO pg_default_tbl (id, i) VALUES (2, 200);
INSERT INTO pg_default_tbl (id, i, x, y) VALUES (3, DEFAULT, DEFAULT, 3.5);
INSERT INTO pg_default_tbl (id, i, x) VALUES (4, NULL, NULL);
SELECT id, i, x, y FROM pg_default_tbl ORDER BY id;

-- CHECK constraints on INSERT and UPDATE (including SQL 3VL where NULL satisfies CHECK)
CREATE TABLE pg_check_tbl (
    id BIGINT PRIMARY KEY,
    x BIGINT CHECK (x > 3),
    y TEXT CHECK (y <> ''),
    z BIGINT,
    CONSTRAINT chk_sum CHECK (x + z > 0)
);

INSERT INTO pg_check_tbl VALUES (1, 5, 'ok', 10);
-- NULL in CHECK evaluates to UNKNOWN, which SQL allows
INSERT INTO pg_check_tbl VALUES (2, NULL, 'null_x', 10);
INSERT INTO pg_check_tbl VALUES (3, 5, NULL, NULL);
-- Failing CHECK constraints
-- @sqlstate
INSERT INTO pg_check_tbl VALUES (4, 3, 'bad_x', 10);
-- @sqlstate
INSERT INTO pg_check_tbl VALUES (5, 5, '', 10);
-- @sqlstate
INSERT INTO pg_check_tbl VALUES (6, 5, 'bad_sum', -5);

-- CHECK constraints enforced on UPDATE
-- @sqlstate
UPDATE pg_check_tbl SET x = 2 WHERE id = 1;
-- @sqlstate
UPDATE pg_check_tbl SET y = '' WHERE id = 1;
-- @sqlstate
UPDATE pg_check_tbl SET z = -10 WHERE id = 1;
UPDATE pg_check_tbl SET x = 10, z = -5 WHERE id = 1;
SELECT id, x, y, z FROM pg_check_tbl ORDER BY id;

-- PRIMARY KEY uniqueness and NOT NULL enforcement
CREATE TABLE pg_pk_tbl (a BIGINT, b BIGINT, v TEXT, PRIMARY KEY (a, b));
INSERT INTO pg_pk_tbl VALUES (1, 1, 'one');
INSERT INTO pg_pk_tbl VALUES (1, 2, 'two');
-- @sqlstate
INSERT INTO pg_pk_tbl VALUES (1, 1, 'dup');
-- @sqlstate
INSERT INTO pg_pk_tbl VALUES (NULL, 3, 'null_a');
-- @sqlstate
INSERT INTO pg_pk_tbl VALUES (2, NULL, 'null_b');
SELECT a, b, v FROM pg_pk_tbl ORDER BY a, b;

-- UNIQUE constraints: single-column, multi-column, and distinct NULL semantics
CREATE TABLE pg_unique_tbl (
    id BIGINT PRIMARY KEY,
    u1 BIGINT UNIQUE,
    u2 BIGINT,
    u3 TEXT,
    UNIQUE (u2, u3)
);

INSERT INTO pg_unique_tbl VALUES (1, 10, 1, 'a');
INSERT INTO pg_unique_tbl VALUES (2, 20, 1, 'b');
-- Multiple NULLs are distinct in SQL UNIQUE constraints
INSERT INTO pg_unique_tbl VALUES (3, NULL, NULL, 'a');
INSERT INTO pg_unique_tbl VALUES (4, NULL, NULL, 'a');
INSERT INTO pg_unique_tbl VALUES (5, 30, 1, NULL);
INSERT INTO pg_unique_tbl VALUES (6, 40, 1, NULL);
-- Duplicate non-NULL values must fail with 23505
-- @sqlstate
INSERT INTO pg_unique_tbl VALUES (7, 10, 2, 'x');
-- @sqlstate
INSERT INTO pg_unique_tbl VALUES (8, 50, 1, 'a');
-- Duplicate via UPDATE must fail with 23505
-- @sqlstate
UPDATE pg_unique_tbl SET u1 = 10 WHERE id = 2;
-- @sqlstate
UPDATE pg_unique_tbl SET u3 = 'a' WHERE id = 2;
-- Updating to a distinct value succeeds
UPDATE pg_unique_tbl SET u1 = 25 WHERE id = 2;

SELECT id, u1, u2, u3 FROM pg_unique_tbl ORDER BY id;

-- NOT NULL enforcement on INSERT and UPDATE
DROP TABLE IF EXISTS pg_nn_tbl;
CREATE TABLE pg_nn_tbl (id BIGINT PRIMARY KEY, name TEXT NOT NULL);
INSERT INTO pg_nn_tbl VALUES (1, 'alice');
-- @sqlstate
INSERT INTO pg_nn_tbl VALUES (2, NULL);
-- @sqlstate
UPDATE pg_nn_tbl SET name = NULL WHERE id = 1;
SELECT id, name FROM pg_nn_tbl ORDER BY id;

-- Type bounds: SMALLINT, INT, VARCHAR(n), CHAR(n) enforcement and CAST semantics
DROP TABLE IF EXISTS pg_bounds_tbl;
CREATE TABLE pg_bounds_tbl (
    id SMALLINT PRIMARY KEY,
    n INT,
    vc VARCHAR(4),
    ch CHAR(3)
);
INSERT INTO pg_bounds_tbl VALUES (-32768, -2147483648, 'abcd  ', 'x');
INSERT INTO pg_bounds_tbl VALUES (32767, 2147483647, 'ok', 'yz   ');
-- @sqlstate
INSERT INTO pg_bounds_tbl VALUES (32768, 1, 'ok', 'a');
-- @sqlstate
INSERT INTO pg_bounds_tbl VALUES (1, 2147483648, 'ok', 'a');
-- @sqlstate
INSERT INTO pg_bounds_tbl VALUES (1, 1, 'abcde', 'a');
-- @sqlstate
INSERT INTO pg_bounds_tbl VALUES (1, 1, 'ok', 'abcd');
SELECT id, n, vc, ch FROM pg_bounds_tbl ORDER BY id;
SELECT 'abcdef'::varchar(3), 'a'::char(4), 'abcdef'::char(4);

-- Unified PostgreSQL identifier case-folding (unquoted folds to lowercase, quoted preserves case)
DROP TABLE IF EXISTS pg_case_tbl;
DROP TABLE IF EXISTS "PgMixedCase";
CREATE TABLE Pg_Case_Tbl (Id INT PRIMARY KEY, Val TEXT);
INSERT INTO PG_CASE_TBL (id, VAL) VALUES (1, 'ok');
SELECT ID, val FROM pg_case_tbl;
-- @sqlstate
SELECT * FROM "Pg_Case_Tbl";
-- @sqlstate
SELECT "Id" FROM pg_case_tbl;
CREATE TABLE "PgMixedCase" ("Col" INT PRIMARY KEY, col INT);
INSERT INTO "PgMixedCase" ("Col", col) VALUES (10, 20);
SELECT "Col", col, COL FROM "PgMixedCase";

-- ALTER TABLE ADD COLUMN ... NOT NULL without DEFAULT: allowed on empty table, 23502 on non-empty
DROP TABLE IF EXISTS pg_alter_nn;
CREATE TABLE pg_alter_nn (id INT PRIMARY KEY);
ALTER TABLE pg_alter_nn ADD COLUMN req INT NOT NULL;
-- @sqlstate
INSERT INTO pg_alter_nn (id, req) VALUES (1, NULL);
INSERT INTO pg_alter_nn (id, req) VALUES (1, 42);
-- @sqlstate
ALTER TABLE pg_alter_nn ADD COLUMN req2 INT NOT NULL;
SELECT id, req FROM pg_alter_nn ORDER BY id;
DROP TABLE pg_alter_nn;

DROP TABLE "PgMixedCase";
DROP TABLE pg_case_tbl;
DROP TABLE pg_bounds_tbl;
DROP TABLE pg_nn_tbl;
DROP TABLE pg_unique_tbl;
DROP TABLE pg_pk_tbl;
DROP TABLE pg_check_tbl;
DROP TABLE pg_default_tbl;
