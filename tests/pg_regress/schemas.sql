-- Adapted from PostgreSQL pg_regress: namespace.sql
-- Covers CREATE SCHEMA [IF NOT EXISTS], DROP SCHEMA [IF EXISTS] [RESTRICT | CASCADE],
-- SET search_path shadowing across tables/views/sequences, current_schema(),
-- current_schemas(), pg_table_is_visible(), 3-part schema.table.col refs,
-- and pg_namespace / information_schema.schemata introspection.

DROP SCHEMA IF EXISTS s_alpha CASCADE;
DROP SCHEMA IF EXISTS s_beta CASCADE;
DROP TABLE IF EXISTS public.shadow_t;

CREATE SCHEMA s_alpha;
CREATE SCHEMA IF NOT EXISTS s_alpha;
CREATE SCHEMA s_beta;

-- Duplicate schema returns 42P06
-- @sqlstate
CREATE SCHEMA s_alpha;

-- Creating table in missing schema returns 3F000
-- @sqlstate
CREATE TABLE s_missing.t (id INT PRIMARY KEY);

-- Shadowed tables across public, s_alpha, s_beta
CREATE TABLE public.shadow_t (id INT PRIMARY KEY, src TEXT NOT NULL);
CREATE TABLE s_alpha.shadow_t (id INT PRIMARY KEY, src TEXT NOT NULL);
CREATE TABLE s_beta.shadow_t (id INT PRIMARY KEY, src TEXT NOT NULL);

INSERT INTO public.shadow_t VALUES (1, 'public');
INSERT INTO s_alpha.shadow_t VALUES (1, 'alpha');
INSERT INTO s_beta.shadow_t VALUES (1, 'beta');

-- 3-part schema.table.col reference in SELECT and RETURNING
SELECT s_alpha.shadow_t.id, s_alpha.shadow_t.src FROM s_alpha.shadow_t;
INSERT INTO s_beta.shadow_t VALUES (2, 'beta2') RETURNING s_beta.shadow_t.id, s_beta.shadow_t.src;

-- Views and sequences inside custom schemas
CREATE VIEW s_alpha.v_shadow AS SELECT id, src FROM s_alpha.shadow_t;
CREATE SEQUENCE s_alpha.local_seq START WITH 42;

-- SET search_path resolution, shadowing, current_schema, current_schemas, pg_table_is_visible
-- @tx
SET search_path TO s_alpha, public;
SELECT current_schema();
SELECT current_schemas(false);
SELECT current_schemas(true);
SELECT src FROM shadow_t ORDER BY id;
SELECT src FROM v_shadow ORDER BY id;
SELECT nextval('local_seq');
SELECT n.nspname, c.relname, pg_table_is_visible(c.oid) AS visible
  FROM pg_catalog.pg_class c
  JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
  WHERE c.relname = 'shadow_t'
  ORDER BY n.nspname;

SET search_path TO s_beta, s_alpha, public;
SELECT current_schema();
SELECT id, src FROM shadow_t ORDER BY id;
SELECT src FROM v_shadow ORDER BY id;

-- Unqualified CREATE TABLE lands in first existing schema on search_path (s_beta)
CREATE TABLE auto_placed (id SERIAL PRIMARY KEY, v TEXT);
INSERT INTO auto_placed (v) VALUES ('in-beta');
SELECT table_schema, table_name
  FROM information_schema.tables
  WHERE table_name = 'auto_placed';

-- Schema-first search_path: a view in s_alpha shadows a base table in s_beta
CREATE TABLE s_beta.mix_rel (id INT PRIMARY KEY, src TEXT);
INSERT INTO s_beta.mix_rel VALUES (1, 'table-in-beta');
CREATE VIEW s_alpha.mix_rel AS SELECT 1 AS id, 'view-in-alpha' AS src;
SET search_path TO s_alpha, s_beta, public;
SELECT id, src FROM mix_rel;
-- DML/DDL targeting unqualified mix_rel resolves s_alpha.mix_rel (view), not s_beta.mix_rel (table)
-- @error
DROP TABLE mix_rel;
SELECT id, src FROM s_beta.mix_rel;

-- Symmetrically, a base table in s_alpha shadows a view in s_beta for DROP VIEW
CREATE TABLE s_alpha.mix_tbl (id INT PRIMARY KEY);
CREATE VIEW s_beta.mix_tbl AS SELECT 1 AS id;
-- @error
DROP VIEW mix_tbl;
SELECT id FROM s_beta.mix_tbl;

-- Canonical schema-qualified CREATE VIEW is invariant to later search_path changes
CREATE VIEW v_pinned AS SELECT id, src FROM shadow_t;
SET search_path TO s_beta, public;
SELECT id, src FROM s_alpha.v_pinned ORDER BY id;

RESET search_path;
SELECT current_schema();
SELECT src FROM shadow_t ORDER BY id;
-- @end_tx

-- Catalog introspection
SELECT nspname FROM pg_catalog.pg_namespace WHERE nspname IN ('s_alpha', 's_beta') ORDER BY nspname;
SELECT schema_name FROM information_schema.schemata WHERE schema_name IN ('s_alpha', 's_beta') ORDER BY schema_name;

-- DROP SCHEMA RESTRICT fails on non-empty schema with 2BP01
-- @sqlstate
DROP SCHEMA s_alpha;

-- DROP SCHEMA CASCADE removes contained views, tables, and sequences
DROP SCHEMA s_alpha CASCADE;
DROP SCHEMA s_beta CASCADE;
DROP SCHEMA IF EXISTS s_alpha;

SELECT nspname FROM pg_catalog.pg_namespace WHERE nspname IN ('s_alpha', 's_beta') ORDER BY nspname;
DROP TABLE public.shadow_t;
