-- Differential PostgreSQL 19 compatibility tests for:
-- 1. FOREIGN KEY ON DELETE SET DEFAULT / ON UPDATE SET DEFAULT
-- 2. COMMENT ON (table, column, index, view, schema, type, constraint) + obj_description / col_description
-- 3. SQL PREPARE / EXECUTE / DEALLOCATE

DROP VIEW IF EXISTS pg_compat_v;
DROP TABLE IF EXISTS pg_compat_child;
DROP TABLE IF EXISTS pg_compat_parent;
DROP TYPE IF EXISTS pg_compat_status;

-- 1. ON DELETE SET DEFAULT / ON UPDATE SET DEFAULT
CREATE TYPE pg_compat_status AS ENUM ('fallback', 'active');
CREATE TABLE pg_compat_parent (
    id INT PRIMARY KEY,
    st pg_compat_status UNIQUE
);
INSERT INTO pg_compat_parent VALUES (0, 'fallback'), (1, 'active'), (2, NULL);

CREATE TABLE pg_compat_child (
    id INT PRIMARY KEY,
    pid INT NOT NULL DEFAULT 0 REFERENCES pg_compat_parent(id) ON DELETE SET DEFAULT,
    pst pg_compat_status DEFAULT 'fallback' REFERENCES pg_compat_parent(st) ON DELETE SET DEFAULT ON UPDATE SET DEFAULT
);
INSERT INTO pg_compat_child VALUES (10, 1, 'active');

SELECT confdeltype, confupdtype
  FROM pg_constraint
  WHERE conname = 'pg_compat_child_pst_fkey';

DELETE FROM pg_compat_parent WHERE id = 1;
SELECT id, pid, pst::text FROM pg_compat_child ORDER BY id;

-- ON UPDATE SET DEFAULT on mutable UNIQUE column
UPDATE pg_compat_parent SET st = 'active' WHERE id = 2;
UPDATE pg_compat_child SET pst = 'active' WHERE id = 10;
UPDATE pg_compat_parent SET st = NULL WHERE id = 2;
SELECT id, pid, pst::text FROM pg_compat_child ORDER BY id;

-- Deleting parent row referenced by child's default fails 23503
-- @sqlstate
DELETE FROM pg_compat_parent WHERE id = 0;

-- 2. COMMENT ON + obj_description / col_description
CREATE INDEX pg_compat_child_pid_idx ON pg_compat_child (pid);
CREATE VIEW pg_compat_v AS SELECT id, pid FROM pg_compat_child;

COMMENT ON TABLE pg_compat_parent IS 'parent table doc';
COMMENT ON COLUMN pg_compat_parent.st IS 'status column doc';
COMMENT ON INDEX pg_compat_child_pid_idx IS 'pid index doc';
COMMENT ON VIEW pg_compat_v IS 'child view doc';
COMMENT ON COLUMN pg_compat_v.pid IS 'view pid doc';
COMMENT ON TYPE pg_compat_status IS 'status enum doc';
COMMENT ON CONSTRAINT pg_compat_child_pid_fkey ON pg_compat_child IS 'pid fk doc';

SELECT obj_description('pg_compat_parent'::regclass, 'pg_class'),
       col_description('pg_compat_parent'::regclass, 2),
       obj_description('pg_compat_child_pid_idx'::regclass, 'pg_class'),
       obj_description('pg_compat_v'::regclass, 'pg_class'),
       col_description('pg_compat_v'::regclass, 2);

SELECT obj_description(oid, 'pg_type') FROM pg_type WHERE typname = 'pg_compat_status';
SELECT obj_description(oid, 'pg_constraint') FROM pg_constraint WHERE conname = 'pg_compat_child_pid_fkey';

COMMENT ON TABLE pg_compat_parent IS NULL;
SELECT obj_description('pg_compat_parent'::regclass, 'pg_class');

COMMENT ON COLUMN pg_compat_parent.st IS '';
SELECT col_description('pg_compat_parent'::regclass, 2);

-- Wrong object type / missing object SQLSTATEs match PG 19
-- @sqlstate
COMMENT ON TABLE pg_compat_v IS 'wrong kind';
-- @sqlstate
COMMENT ON VIEW pg_compat_parent IS 'wrong kind';
-- @sqlstate
COMMENT ON TABLE pg_compat_child_pid_idx IS 'wrong kind';
-- @sqlstate
COMMENT ON VIEW pg_compat_child_pid_idx IS 'wrong kind';
-- @sqlstate
COMMENT ON COLUMN pg_compat_parent.no_such_col IS 'missing col';
-- @sqlstate
COMMENT ON CONSTRAINT no_such_con ON pg_compat_parent IS 'missing con';
-- @sqlstate
COMMENT ON CONSTRAINT any_con ON pg_compat_v IS 'view con';
-- @sqlstate
TRUNCATE pg_compat_v;

-- Strict 2-arg obj_description matches bare lowercase catalog name only
COMMENT ON TABLE pg_compat_parent IS 'strict cat doc';
SELECT obj_description('pg_compat_parent'::regclass, 'pg_class'),
       obj_description('pg_compat_parent'::regclass, 'pg_catalog.pg_class'),
       obj_description('pg_compat_parent'::regclass, 'PG_CLASS');

-- DROP CONSTRAINT on UNIQUE and PK clears comments (never resurrects)
CREATE TABLE pg_compat_uq (id INT NOT NULL PRIMARY KEY, u INT CONSTRAINT pg_compat_uq_u UNIQUE);
COMMENT ON CONSTRAINT pg_compat_uq_u ON pg_compat_uq IS 'old uq';
ALTER TABLE pg_compat_uq DROP CONSTRAINT pg_compat_uq_u;
ALTER TABLE pg_compat_uq ADD CONSTRAINT pg_compat_uq_u UNIQUE (u);
SELECT obj_description(oid, 'pg_constraint') FROM pg_constraint WHERE conname = 'pg_compat_uq_u';

COMMENT ON CONSTRAINT pg_compat_uq_pkey ON pg_compat_uq IS 'old pk';
ALTER TABLE pg_compat_uq DROP CONSTRAINT pg_compat_uq_pkey;
ALTER TABLE pg_compat_uq ADD CONSTRAINT pg_compat_uq_pkey PRIMARY KEY (id);
SELECT obj_description(oid, 'pg_constraint') FROM pg_constraint WHERE conname = 'pg_compat_uq_pkey';
DROP TABLE pg_compat_uq;

-- ON DELETE SET DEFAULT with enum CHECK constraint (both failing 23514 and passing)
CREATE TABLE pg_compat_echk (
    id INT PRIMARY KEY,
    st pg_compat_status DEFAULT 'fallback'::pg_compat_status
        REFERENCES pg_compat_parent(st) ON DELETE SET DEFAULT,
    CHECK (st <> 'fallback'::pg_compat_status)
);
INSERT INTO pg_compat_parent VALUES (9, 'active');
INSERT INTO pg_compat_echk VALUES (1, 'active');
-- @sqlstate
DELETE FROM pg_compat_parent WHERE id = 9;
DROP TABLE pg_compat_echk;
CREATE TABLE pg_compat_echk_ok (
    id INT PRIMARY KEY,
    st pg_compat_status DEFAULT 'fallback'::pg_compat_status
        REFERENCES pg_compat_parent(st) ON DELETE SET DEFAULT,
    CHECK (st = 'fallback'::pg_compat_status OR st = 'active'::pg_compat_status)
);
INSERT INTO pg_compat_echk_ok VALUES (1, 'active');
DELETE FROM pg_compat_parent WHERE id = 9;
SELECT id, st::text FROM pg_compat_echk_ok;
DROP TABLE pg_compat_echk_ok;

-- 3. SQL PREPARE / EXECUTE / DEALLOCATE
PREPARE pg_compat_sel (int) AS SELECT id, pid FROM pg_compat_child WHERE id = $1;
EXECUTE pg_compat_sel (10);
EXECUTE PG_COMPAT_SEL (5 + 5);

PREPARE pg_compat_ins (int, int, pg_compat_status) AS
    INSERT INTO pg_compat_child VALUES ($1, $2, $3) RETURNING id, pid, pst::text;
EXECUTE pg_compat_ins (20, 0, 'fallback');
EXECUTE pg_compat_ins (21, 0, NULL);

-- NUMERIC, NUMERIC(p, s), NUMERIC[] scale preservation & Enum -> Text
PREPARE pg_compat_num (numeric) AS SELECT $1;
EXECUTE pg_compat_num (1.2345678);
EXECUTE pg_compat_num ('1.2345678');
EXECUTE pg_compat_num (1.5);
EXECUTE pg_compat_num (NULL);

PREPARE pg_compat_num_ps (numeric(10, 2)) AS SELECT $1;
EXECUTE pg_compat_num_ps (1.25);
EXECUTE pg_compat_num_ps (NULL);

PREPARE pg_compat_num_arr (numeric[]) AS SELECT $1;
EXECUTE pg_compat_num_arr ('{1.5,2.5}');

PREPARE pg_compat_txt (text) AS SELECT $1;
EXECUTE pg_compat_txt ('active'::pg_compat_status);

-- Parenthesized UNION ALL + ORDER BY + FETCH FIRST WITH TIES
(SELECT id FROM pg_compat_child WHERE id <= 20 UNION ALL SELECT id FROM pg_compat_child WHERE id = 20 ORDER BY id)
    FETCH FIRST 2 ROWS WITH TIES;

-- Duplicate name (42P05), wrong arity (42601), missing stmt (26000), disallowed exprs
-- @sqlstate
PREPARE pg_compat_sel AS SELECT 1;
-- @sqlstate
EXECUTE pg_compat_sel (1, 2);
-- @sqlstate
EXECUTE pg_compat_sel (DEFAULT);
-- @sqlstate
EXECUTE pg_compat_no_such_stmt;
-- @sqlstate
EXECUTE pg_compat_sel (col_x);
-- @sqlstate
EXECUTE pg_compat_sel (count(*));
-- @sqlstate
EXECUTE pg_compat_sel ((SELECT 1));

DEALLOCATE PREPARE pg_compat_sel;
-- @sqlstate
DEALLOCATE pg_compat_sel;
DEALLOCATE pg_compat_ins;
DEALLOCATE pg_compat_num;
DEALLOCATE pg_compat_num_ps;
DEALLOCATE pg_compat_num_arr;
DEALLOCATE pg_compat_txt;

-- 4. Renamed PK/UNIQUE deduplication, stale-name rejection, cascade, and name reuse
CREATE TABLE pg_compat_r1 (id INT PRIMARY KEY, u INT CONSTRAINT pg_compat_r1_uq UNIQUE, x INT);
COMMENT ON CONSTRAINT pg_compat_r1_pkey ON pg_compat_r1 IS 'r1_pk_doc';
COMMENT ON CONSTRAINT pg_compat_r1_uq ON pg_compat_r1 IS 'r1_uq_doc';
COMMENT ON INDEX pg_compat_r1_uq IS 'r1_uq_idx_doc';
ALTER TABLE pg_compat_r1 RENAME CONSTRAINT pg_compat_r1_pkey TO pg_compat_r1_pk2;
ALTER TABLE pg_compat_r1 RENAME CONSTRAINT pg_compat_r1_uq TO pg_compat_r1_uq2;
SELECT c.conname, c.contype, obj_description(c.oid, 'pg_constraint')
  FROM pg_constraint c
  WHERE c.conrelid = 'pg_compat_r1'::regclass AND c.contype IN ('p', 'u')
  ORDER BY c.conname;
SELECT i.relname, obj_description(i.oid, 'pg_class')
  FROM pg_index ix JOIN pg_class i ON i.oid = ix.indexrelid
  WHERE ix.indrelid = 'pg_compat_r1'::regclass
  ORDER BY i.relname;
-- @sqlstate
COMMENT ON CONSTRAINT pg_compat_r1_uq ON pg_compat_r1 IS 'stale';
-- @sqlstate
COMMENT ON INDEX pg_compat_r1_uq IS 'stale';
-- @sqlstate
ALTER TABLE pg_compat_r1 DROP CONSTRAINT pg_compat_r1_uq;
-- @sqlstate
ALTER TABLE pg_compat_r1 DROP CONSTRAINT pg_compat_r1_pkey;
CREATE INDEX pg_compat_r1_uq ON pg_compat_r1 (x);
CREATE TABLE pg_compat_r1b (id INT PRIMARY KEY, z INT CONSTRAINT pg_compat_r1_pkey UNIQUE);
DROP TABLE pg_compat_r1b;
DROP TABLE pg_compat_r1;

CREATE TYPE pg_compat_r1_enum AS ENUM ('x', 'y');
CREATE TABLE pg_compat_r1_et (id INT PRIMARY KEY, e pg_compat_r1_enum CONSTRAINT pg_compat_r1_euq UNIQUE);
ALTER TABLE pg_compat_r1_et RENAME CONSTRAINT pg_compat_r1_euq TO pg_compat_r1_euq2;
DROP TYPE pg_compat_r1_enum CASCADE;
DROP TABLE pg_compat_r1_et;

-- 5. col_description(oid, 0), custom-schema default UNIQUE, and COMMENT ON edge SQLSTATEs
SELECT col_description('pg_compat_parent'::regclass, 0),
       col_description('pg_compat_v'::regclass, 0),
       col_description('pg_compat_child_pid_idx'::regclass, 0),
       col_description('pg_compat_parent'::regclass, -1);

-- Trimmed/signed/radix text inputs + invalid syntax (22P02), overflow (22003), wrong types (42883)
SELECT col_description('pg_compat_parent'::regclass, '  0  '),
       col_description('pg_compat_parent'::regclass, '  2  '),
       col_description('pg_compat_parent'::regclass, '+2'),
       col_description('pg_compat_parent'::regclass, '0x2'),
       col_description('pg_compat_parent'::regclass, '-1'),
       obj_description('  0  ', 'pg_class'),
       obj_description('  0  '),
       obj_description('-1', 'pg_class');
-- @sqlstate
SELECT col_description('pg_compat_parent'::regclass, 'abc');
-- @sqlstate
SELECT col_description('pg_compat_parent'::regclass, '');
-- @sqlstate
SELECT col_description('pg_compat_parent'::regclass, '   ');
-- @sqlstate
SELECT col_description('abc', 1);
-- @sqlstate
SELECT col_description(NULL, 'abc');
-- @sqlstate
SELECT col_description('abc', NULL);
-- @sqlstate
SELECT obj_description('abc', 'pg_class');
-- @sqlstate
SELECT obj_description('', 'pg_class');
-- @sqlstate
SELECT obj_description('abc');
-- @sqlstate
SELECT obj_description('abc', NULL);
-- @sqlstate
SELECT obj_description('99999999999999999999', 'pg_class');
-- @sqlstate
SELECT obj_description('99999999999999999999');
-- @sqlstate
SELECT col_description('99999999999999999999', 1);
-- @sqlstate
SELECT col_description('pg_compat_parent'::regclass, '2147483648');
-- @sqlstate
SELECT col_description('pg_compat_parent'::regclass, '-2147483649');
-- @sqlstate
SELECT col_description('pg_compat_parent'::regclass, '99999999999999999999');
-- @sqlstate
SELECT obj_description(true, 'pg_class');
-- @sqlstate
SELECT obj_description(1.5, 'pg_class');
-- @sqlstate
SELECT obj_description('pg_compat_parent'::regclass, 123);
-- @sqlstate
SELECT col_description('pg_compat_parent'::regclass, true);
-- @sqlstate
SELECT col_description('pg_compat_parent'::regclass, 1.5);
-- @sqlstate
SELECT pg_get_constraintdef('abc');
-- @sqlstate
SELECT pg_get_indexdef('abc');
-- @sqlstate
SELECT pg_get_indexdef('pg_compat_child_pid_idx'::regclass, 'abc', true);
-- @sqlstate
SELECT pg_table_is_visible('abc');

CREATE SEQUENCE pg_compat_seq;
-- @sqlstate
COMMENT ON COLUMN pg_compat_seq.v IS 'missing seq col';
-- @sqlstate
COMMENT ON COLUMN pg_compat_seq.last_value IS 'seq col wrong kind';
-- @sqlstate
COMMENT ON COLUMN pg_compat_child_pid_idx.no_such IS 'missing idx col';
-- @sqlstate
COMMENT ON CONSTRAINT any_con ON pg_compat_seq IS 'seq con';
-- @sqlstate
COMMENT ON CONSTRAINT any_con ON pg_compat_child_pid_idx IS 'idx con';
DROP SEQUENCE pg_compat_seq;

CREATE SCHEMA compat_sch;
CREATE TABLE compat_sch.t (id INT PRIMARY KEY, u INT UNIQUE);
COMMENT ON CONSTRAINT t_u_key ON compat_sch.t IS 'sch uq doc';
ALTER TABLE compat_sch.t RENAME CONSTRAINT t_u_key TO u_ren;
SELECT c.conname, obj_description(c.oid, 'pg_constraint')
  FROM pg_constraint c
  WHERE c.conrelid = 'compat_sch.t'::regclass AND c.contype = 'u';
DROP TABLE compat_sch.t;
DROP SCHEMA compat_sch;

-- 6. EXECUTE untyped text param parsing (bool/int/timestamp) & float/array -> numeric precision
PREPARE pg_compat_pb (bool) AS SELECT $1;
EXECUTE pg_compat_pb ('t');
EXECUTE pg_compat_pb ('no');
EXECUTE pg_compat_pb ('1');
EXECUTE pg_compat_pb ('  true  ');
-- @sqlstate
EXECUTE pg_compat_pb ('o');

PREPARE pg_compat_pi2 (smallint) AS SELECT $1;
EXECUTE pg_compat_pi2 ('  42  ');
-- @sqlstate
EXECUTE pg_compat_pi2 ('99999');

PREPARE pg_compat_pts (timestamp) AS SELECT $1;
EXECUTE pg_compat_pts ('2025-07-04');
EXECUTE pg_compat_pts ('  2025-07-04 12:30:00  ');
EXECUTE pg_compat_pts ('2025-07-04 12:30:00+02');

PREPARE pg_compat_fnum (numeric) AS SELECT $1;
EXECUTE pg_compat_fnum (0.0000001::float8);
EXECUTE pg_compat_fnum (0.0000001::real);
EXECUTE pg_compat_fnum (1.2345678::float8);
EXECUTE pg_compat_fnum (1.5::float8);
-- @sqlstate
EXECUTE pg_compat_fnum ('1.23'::text);

PREPARE pg_compat_farr (numeric[]) AS SELECT $1;
EXECUTE pg_compat_farr (ARRAY[1, 2]);
EXECUTE pg_compat_farr (ARRAY[1.2345678::float8, 0.0000001::float8]);
EXECUTE pg_compat_farr (ARRAY[]::int[]);
-- @sqlstate
EXECUTE pg_compat_farr (ARRAY[]::bool[]);
-- @sqlstate
EXECUTE pg_compat_farr (ARRAY[NULL]::bool[]);

DEALLOCATE pg_compat_pb;
DEALLOCATE pg_compat_pi2;
DEALLOCATE pg_compat_pts;
DEALLOCATE pg_compat_fnum;
DEALLOCATE pg_compat_farr;

-- 7. Custom-schema default PK/UNIQUE index regclass, pg_catalog views, search_path, RENAME & mixed-case
CREATE SCHEMA compat_ixs;
CREATE SCHEMA compat_ixs2;
CREATE TABLE compat_ixs.t (id INT PRIMARY KEY, u INT UNIQUE, v INT);
CREATE INDEX compat_ixs_my_ix ON compat_ixs.t (v);
CREATE TABLE compat_ixs2.t (id INT PRIMARY KEY, u INT UNIQUE);

COMMENT ON INDEX compat_ixs.t_pkey IS 'pk_i';
COMMENT ON INDEX compat_ixs.t_u_key IS 'uq_i';
COMMENT ON INDEX compat_ixs.compat_ixs_my_ix IS 'ex_i';
COMMENT ON INDEX compat_ixs2.t_pkey IS 'pk_i2';

SELECT obj_description('compat_ixs.t_pkey'::regclass, 'pg_class'),
       obj_description('compat_ixs.t_u_key'::regclass, 'pg_class'),
       col_description('compat_ixs.t_u_key'::regclass, 0),
       obj_description('compat_ixs.compat_ixs_my_ix'::regclass, 'pg_class'),
       obj_description('compat_ixs2.t_pkey'::regclass, 'pg_class'),
       to_regclass('"compat_ixs"."t_u_key"') IS NOT NULL;

SELECT i.relname, i.oid::regclass::text, pg_get_indexdef(i.oid)
  FROM pg_index ix JOIN pg_class i ON i.oid = ix.indexrelid
  WHERE ix.indrelid = 'compat_ixs.t'::regclass
  ORDER BY 1;

SELECT schemaname, tablename, indexname, indexdef
  FROM pg_indexes
  WHERE schemaname = 'compat_ixs'
  ORDER BY indexname;

SELECT conname, contype
  FROM pg_constraint
  WHERE conrelid = 'compat_ixs.t'::regclass AND contype IN ('p', 'u')
  ORDER BY conname;

-- @tx
SET search_path TO compat_ixs, compat_ixs2, public;
SELECT obj_description('t_pkey'::regclass, 'pg_class'),
       obj_description('t_u_key'::regclass, 'pg_class'),
       col_description('t_pkey'::regclass, 0);
SELECT i.oid::regclass::text, pg_table_is_visible(i.oid)
  FROM pg_index ix JOIN pg_class i ON i.oid = ix.indexrelid
  WHERE ix.indrelid IN ('compat_ixs.t'::regclass, 'compat_ixs2.t'::regclass)
  ORDER BY 1;
RESET search_path;
-- @end_tx

ALTER TABLE compat_ixs.t RENAME TO t2;
SELECT i.relname, i.oid::regclass::text, obj_description(i.oid, 'pg_class'), pg_get_indexdef(i.oid)
  FROM pg_index ix JOIN pg_class i ON i.oid = ix.indexrelid
  WHERE ix.indrelid = 'compat_ixs.t2'::regclass
  ORDER BY 1;

ALTER TABLE compat_ixs.t2 RENAME CONSTRAINT t_u_key TO compat_ixs_u_ren;
SELECT i.relname, i.oid::regclass::text, obj_description('compat_ixs.compat_ixs_u_ren'::regclass, 'pg_class')
  FROM pg_index ix JOIN pg_class i ON i.oid = ix.indexrelid
  WHERE ix.indrelid = 'compat_ixs.t2'::regclass
  ORDER BY 1;
-- @sqlstate
SELECT 'compat_ixs.t_u_key'::regclass;

CREATE TABLE compat_ixs."MyTbl" (id INT PRIMARY KEY, u INT UNIQUE);
COMMENT ON INDEX compat_ixs."MyTbl_pkey" IS 'mc_pk';
-- @sqlstate
COMMENT ON INDEX compat_ixs.mytbl_pkey IS 'wrong_case';
SELECT obj_description('compat_ixs."MyTbl_pkey"'::regclass, 'pg_class'),
       to_regclass('compat_ixs."MyTbl_pkey"') IS NOT NULL,
       to_regclass('compat_ixs.mytbl_pkey') IS NULL;
SELECT i.relname, i.oid::regclass::text, pg_get_indexdef(i.oid)
  FROM pg_index ix JOIN pg_class i ON i.oid = ix.indexrelid
  WHERE ix.indrelid = 'compat_ixs."MyTbl"'::regclass
  ORDER BY 1;

DROP SCHEMA compat_ixs CASCADE;
DROP SCHEMA compat_ixs2 CASCADE;

-- 8. Quoted mixed-case constraint/index/column exact-case matching & coexistence
CREATE TABLE pg_compat_mc_p (id INT PRIMARY KEY);
CREATE TABLE pg_compat_mc_t (
  id INT PRIMARY KEY,
  u1 INT CONSTRAINT "PgMcUq" UNIQUE,
  u2 INT CONSTRAINT "PgMcUq2" UNIQUE,
  a INT CONSTRAINT "PgMcCk" CHECK (a > 0),
  pid INT CONSTRAINT "PgMcFk" REFERENCES pg_compat_mc_p(id),
  "PgMcCol" INT
);
COMMENT ON CONSTRAINT "PgMcUq" ON pg_compat_mc_t IS 'uq_up';
COMMENT ON CONSTRAINT "PgMcCk" ON pg_compat_mc_t IS 'ck_up';
COMMENT ON CONSTRAINT "PgMcFk" ON pg_compat_mc_t IS 'fk_up';
COMMENT ON INDEX "PgMcUq" IS 'ix_up';
COMMENT ON COLUMN pg_compat_mc_t."PgMcCol" IS 'col_up';

-- @sqlstate
ALTER TABLE pg_compat_mc_t DROP CONSTRAINT pgmcuq;
-- @sqlstate
ALTER TABLE pg_compat_mc_t DROP CONSTRAINT pgmcck;
-- @sqlstate
ALTER TABLE pg_compat_mc_t DROP CONSTRAINT pgmcfk;
-- @sqlstate
ALTER TABLE pg_compat_mc_t RENAME CONSTRAINT pgmcuq2 TO pgmc_bad;
-- @sqlstate
ALTER TABLE pg_compat_mc_t VALIDATE CONSTRAINT pgmcck;
-- @sqlstate
COMMENT ON CONSTRAINT pgmcuq ON pg_compat_mc_t IS 'bad';
-- @sqlstate
COMMENT ON CONSTRAINT pgmcck ON pg_compat_mc_t IS 'bad';
-- @sqlstate
COMMENT ON CONSTRAINT pgmcfk ON pg_compat_mc_t IS 'bad';
-- @sqlstate
COMMENT ON INDEX pgmcuq IS 'bad';
-- @sqlstate
COMMENT ON COLUMN pg_compat_mc_t.pgmccol IS 'bad';

ALTER TABLE pg_compat_mc_t ADD COLUMN u3 INT;
ALTER TABLE pg_compat_mc_t ADD CONSTRAINT pgmcuq UNIQUE (u3);
ALTER TABLE pg_compat_mc_t ADD CONSTRAINT pgmcck CHECK (a < 100);
ALTER TABLE pg_compat_mc_t ADD CONSTRAINT pgmcfk FOREIGN KEY (pid) REFERENCES pg_compat_mc_p(id);
ALTER TABLE pg_compat_mc_t ADD COLUMN pgmccol INT;
COMMENT ON CONSTRAINT pgmcuq ON pg_compat_mc_t IS 'uq_lo';
COMMENT ON CONSTRAINT pgmcck ON pg_compat_mc_t IS 'ck_lo';
COMMENT ON CONSTRAINT pgmcfk ON pg_compat_mc_t IS 'fk_lo';
COMMENT ON INDEX pgmcuq IS 'ix_lo';
COMMENT ON COLUMN pg_compat_mc_t.pgmccol IS 'col_lo';

TRUNCATE pg_compat_mc_t;
ALTER TABLE pg_compat_mc_t ALTER COLUMN a TYPE BIGINT;

SELECT c.conname, obj_description(c.oid, 'pg_constraint')
  FROM pg_constraint c
  WHERE c.conrelid = 'pg_compat_mc_t'::regclass
    AND c.conname IN ('PgMcUq', 'pgmcuq', 'PgMcCk', 'pgmcck', 'PgMcFk', 'pgmcfk')
  ORDER BY c.conname COLLATE "C";

SELECT obj_description('"PgMcUq"'::regclass, 'pg_class'),
       obj_description('pgmcuq'::regclass, 'pg_class');

ALTER TABLE pg_compat_mc_t DROP CONSTRAINT pgmcuq;
ALTER TABLE pg_compat_mc_t DROP CONSTRAINT pgmcck;
ALTER TABLE pg_compat_mc_t DROP CONSTRAINT pgmcfk;

SELECT c.conname, obj_description(c.oid, 'pg_constraint')
  FROM pg_constraint c
  WHERE c.conrelid = 'pg_compat_mc_t'::regclass
    AND c.conname IN ('PgMcUq', 'pgmcuq', 'PgMcCk', 'pgmcck', 'PgMcFk', 'pgmcfk')
  ORDER BY c.conname COLLATE "C";

ALTER TABLE pg_compat_mc_t RENAME CONSTRAINT "PgMcUq" TO pgmcuq;
ALTER TABLE pg_compat_mc_t RENAME CONSTRAINT "PgMcCk" TO pgmcck;
ALTER TABLE pg_compat_mc_t RENAME CONSTRAINT "PgMcFk" TO pgmcfk;

SELECT c.conname, obj_description(c.oid, 'pg_constraint')
  FROM pg_constraint c
  WHERE c.conrelid = 'pg_compat_mc_t'::regclass
    AND c.conname IN ('pgmcuq', 'pgmcck', 'pgmcfk')
  ORDER BY c.conname COLLATE "C";

DROP TABLE pg_compat_mc_t;
DROP TABLE pg_compat_mc_p;

DROP VIEW pg_compat_v;
DROP TABLE pg_compat_child;
DROP TABLE pg_compat_parent;
DROP TYPE pg_compat_status;
