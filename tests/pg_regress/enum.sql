-- Adapted from PostgreSQL pg_regress: enum.sql
-- Covers CREATE TYPE ... AS ENUM, empty/quoted/unicode labels, duplicate label & type errors,
-- schema-qualified enums & search_path, enum & enum[] columns, DEFAULT/CHECK/PK/UNIQUE/B-tree
-- index scans, definition-order sorting & MIN/MAX/GROUP BY/DISTINCT/ARRAY_AGG/STRING_AGG/
-- JSON_AGG/JSONB_AGG/JSON_OBJECT_AGG, enum_first/enum_last/enum_range, pg_typeof/format_type/
-- to_json/to_jsonb/concat/concat_ws/format/array_to_string, casts, cross-enum mismatch (42883),
-- ALTER TYPE ADD VALUE / RENAME VALUE / RENAME TO, ALTER TABLE ADD COLUMN / ALTER COLUMN TYPE,
-- view dependencies + DROP TYPE RESTRICT/CASCADE/IF EXISTS, transactional DDL & SAVEPOINT,
-- COPY FROM STDIN, and pg_catalog.pg_enum / pg_type / information_schema.columns.

DROP VIEW IF EXISTS enum_v_items;
DROP TABLE IF EXISTS enum_items;
DROP TABLE IF EXISTS enum_copy_t;
DROP TABLE IF EXISTS enum_alter_t;
DROP TYPE IF EXISTS enum_mood;
DROP TYPE IF EXISTS enum_mood_renamed;
DROP TYPE IF EXISTS enum_color;
DROP TYPE IF EXISTS enum_empty;
DROP TYPE IF EXISTS enum_quoted;
DROP SCHEMA IF EXISTS enum_s1 CASCADE;

-- Basic CREATE TYPE ... AS ENUM (non-alphabetical definition order)
CREATE TYPE enum_mood AS ENUM ('sad', 'ok', 'happy');
CREATE TYPE enum_color AS ENUM ('red', 'green', 'blue');
CREATE TYPE enum_empty AS ENUM ();
CREATE TYPE enum_quoted AS ENUM ('a b', 'it''s', 'café', 'x,y', 'NULL', '');

-- Duplicate label and duplicate type errors
-- @sqlstate
CREATE TYPE enum_dup_lbl AS ENUM ('a', 'b', 'a');
-- @sqlstate
CREATE TYPE enum_mood AS ENUM ('x');

-- Scalar casts, pg_typeof, format_type, invalid label error
SELECT 'sad'::enum_mood, 'happy'::enum_mood::text;
SELECT pg_typeof('ok'::enum_mood)::text;
SELECT pg_typeof(ARRAY['sad', 'happy']::enum_mood[])::text;
SELECT ARRAY['sad', 'ok', NULL, 'happy']::enum_mood[];
SELECT ARRAY['a b', 'it''s', 'x,y', 'NULL', '']::enum_quoted[];
SELECT ('a b'::enum_quoted)::text, ('it''s'::enum_quoted)::text, ('café'::enum_quoted)::text;
-- @sqlstate
SELECT 'ecstatic'::enum_mood;

-- Cross-enum comparison fails with 42883 (undefined_function)
-- @sqlstate
SELECT 'sad'::enum_mood = 'red'::enum_color;
-- @sqlstate
SELECT 'sad'::enum_mood < 'red'::enum_color;

-- Enum introspection functions: enum_first, enum_last, enum_range
SELECT enum_first(NULL::enum_mood), enum_last(NULL::enum_mood);
SELECT enum_first('ok'::enum_mood), enum_last('ok'::enum_mood);
SELECT enum_range(NULL::enum_mood);
SELECT enum_range('ok'::enum_mood);
SELECT enum_range('sad'::enum_mood, 'happy'::enum_mood);
SELECT enum_range('ok'::enum_mood, 'ok'::enum_mood);
SELECT enum_range('happy'::enum_mood, 'sad'::enum_mood);
SELECT enum_range(NULL::enum_mood, 'ok'::enum_mood);
SELECT enum_range('ok'::enum_mood, NULL::enum_mood);
SELECT enum_range(NULL::enum_mood, NULL::enum_mood);
-- @sqlstate
SELECT enum_first(NULL::enum_empty);
-- @sqlstate
SELECT enum_last(NULL::enum_empty);
SELECT enum_range(NULL::enum_empty);

-- String, array, and JSON functions on enum values
SELECT concat('m=', 'sad'::enum_mood, ':', NULL::enum_mood);
SELECT concat_ws(',', 'sad'::enum_mood, NULL::enum_mood, 'happy'::enum_mood);
SELECT format('%s -> %s', 'sad'::enum_mood, 'happy'::enum_mood);
SELECT array_to_string(ARRAY['sad', 'ok', 'happy']::enum_mood[], '|');
SELECT to_json('happy'::enum_mood), to_jsonb('happy'::enum_mood);
SELECT to_json(ARRAY['sad', 'happy']::enum_mood[]), to_jsonb(ARRAY['sad', 'happy']::enum_mood[]);
SELECT json_build_object('m', 'ok'::enum_mood, 'a', ARRAY['sad', 'happy']::enum_mood[]);
SELECT jsonb_build_object('m', 'ok'::enum_mood, 'a', ARRAY['sad', 'happy']::enum_mood[]);

-- Table with enum & enum[] columns, DEFAULT, CHECK, PK, UNIQUE, secondary index
CREATE TABLE enum_items (
    id INT PRIMARY KEY,
    mood enum_mood NOT NULL DEFAULT 'ok',
    color enum_color UNIQUE,
    tags enum_mood[] DEFAULT ARRAY['sad', 'happy']::enum_mood[],
    CHECK (mood >= 'sad'::enum_mood)
);
CREATE INDEX enum_items_mood_idx ON enum_items (mood);

INSERT INTO enum_items (id, mood, color) VALUES
    (1, 'happy', 'red'),
    (2, 'sad', 'green'),
    (3, 'ok', 'blue');
INSERT INTO enum_items (id, color) VALUES (4, NULL);

-- Invalid label on INSERT fails with 22P02
-- @sqlstate
INSERT INTO enum_items (id, mood) VALUES (99, 'angry');

-- Definition-order sorting (sad < ok < happy, NOT alphabetical happy < ok < sad)
SELECT id, mood, color, tags FROM enum_items ORDER BY mood, id;
SELECT id, mood FROM enum_items ORDER BY mood DESC, id;

-- Equality, range, BETWEEN, IN, ANY predicates (exercises B-tree index & filter)
SELECT id, mood FROM enum_items WHERE mood = 'ok' ORDER BY id;
SELECT id, mood FROM enum_items WHERE mood > 'sad' ORDER BY id;
SELECT id, mood FROM enum_items WHERE mood <= 'ok' ORDER BY id;
SELECT id, mood FROM enum_items WHERE mood BETWEEN 'sad' AND 'ok' ORDER BY id;
SELECT id, mood FROM enum_items WHERE mood IN ('sad', 'happy') ORDER BY id;
SELECT id, mood FROM enum_items WHERE mood = ANY(ARRAY['sad', 'happy']::enum_mood[]) ORDER BY id;

-- Aggregates, GROUP BY, DISTINCT
SELECT mood, count(*) AS cnt FROM enum_items GROUP BY mood ORDER BY mood;
SELECT DISTINCT mood FROM enum_items ORDER BY mood;
SELECT min(mood), max(mood), count(mood) FROM enum_items;
SELECT array_agg(mood ORDER BY id) FROM enum_items;
SELECT string_agg(mood::text, ',' ORDER BY id) FROM enum_items;
SELECT json_agg(mood ORDER BY id), jsonb_agg(mood ORDER BY id) FROM enum_items;
SELECT json_object_agg(id::text, mood ORDER BY id) FROM enum_items;

-- UPDATE & DELETE with enum values
UPDATE enum_items SET mood = 'happy' WHERE id = 4 RETURNING id, mood;
DELETE FROM enum_items WHERE mood = 'sad' RETURNING id, mood;
SELECT id, mood FROM enum_items ORDER BY id;

-- ALTER TYPE ADD VALUE (end, BEFORE, AFTER, IF NOT EXISTS)
ALTER TYPE enum_mood ADD VALUE 'ecstatic';
ALTER TYPE enum_mood ADD VALUE 'miserable' BEFORE 'sad';
ALTER TYPE enum_mood ADD VALUE 'meh' AFTER 'sad';
ALTER TYPE enum_mood ADD VALUE 'great' BEFORE 'happy';
ALTER TYPE enum_mood ADD VALUE IF NOT EXISTS 'ok';

-- Duplicate ADD VALUE without IF NOT EXISTS fails with 42710
-- @sqlstate
ALTER TYPE enum_mood ADD VALUE 'ok';

-- Verify new sort order on both existing and newly inserted rows
INSERT INTO enum_items (id, mood) VALUES
    (5, 'miserable'),
    (6, 'meh'),
    (7, 'great'),
    (8, 'ecstatic');
SELECT id, mood FROM enum_items ORDER BY mood, id;
SELECT enum_range(NULL::enum_mood);
SELECT min(mood), max(mood) FROM enum_items;

-- ALTER TYPE RENAME VALUE
ALTER TYPE enum_mood RENAME VALUE 'meh' TO 'so-so';
SELECT id, mood FROM enum_items WHERE id = 6;
SELECT enum_range(NULL::enum_mood);

-- RENAME VALUE errors: missing old label / duplicate target label
-- @sqlstate
ALTER TYPE enum_mood RENAME VALUE 'nonexistent' TO 'x';
-- @sqlstate
ALTER TYPE enum_mood RENAME VALUE 'so-so' TO 'ok';

-- pg_catalog.pg_enum, pg_catalog.pg_type, information_schema.columns
SELECT e.enumlabel, e.enumsortorder
FROM pg_catalog.pg_enum e
JOIN pg_catalog.pg_type t ON t.oid = e.enumtypid
WHERE t.typname = 'enum_mood'
ORDER BY e.enumsortorder;

SELECT t.typname, t.typtype, t.typcategory, format_type(t.oid, NULL) AS fmt
FROM pg_catalog.pg_type t
WHERE t.typname IN ('enum_mood', '_enum_mood', 'enum_color')
ORDER BY t.typname;

SELECT column_name, data_type, udt_schema, udt_name
FROM information_schema.columns
WHERE table_schema = 'public' AND table_name = 'enum_items'
ORDER BY ordinal_position;

-- ALTER TYPE RENAME TO
ALTER TYPE enum_mood RENAME TO enum_mood_renamed;
SELECT pg_typeof(mood)::text FROM enum_items WHERE id = 1;
SELECT enum_first(NULL::enum_mood_renamed), enum_last(NULL::enum_mood_renamed);

-- ALTER TABLE ADD COLUMN & ALTER COLUMN TYPE ... USING
CREATE TABLE enum_alter_t (id INT PRIMARY KEY, label TEXT NOT NULL);
INSERT INTO enum_alter_t VALUES (1, 'red'), (2, 'blue');
ALTER TABLE enum_alter_t ADD COLUMN mood enum_mood_renamed DEFAULT 'so-so';
SELECT id, label, mood FROM enum_alter_t ORDER BY id;
ALTER TABLE enum_alter_t ALTER COLUMN label TYPE enum_color USING label::enum_color;
SELECT id, label, pg_typeof(label)::text FROM enum_alter_t ORDER BY id;
ALTER TABLE enum_alter_t ALTER COLUMN label TYPE TEXT USING label::text;
SELECT id, label, pg_typeof(label)::text FROM enum_alter_t ORDER BY id;

-- COPY FROM STDIN with enum column and DEFAULT
CREATE TABLE enum_copy_t (
    id INT PRIMARY KEY,
    mood enum_mood_renamed NOT NULL DEFAULT 'ok',
    tags enum_color[]
);
COPY enum_copy_t (id, mood, tags) FROM STDIN;
-- @copy_stdin
-- |1	miserable	{red,blue}
-- |2	so-so	{green}
-- |3	ecstatic	\N
-- @end_copy
SELECT id, mood, tags FROM enum_copy_t ORDER BY id;

-- Schema-qualified enums & search_path
CREATE SCHEMA enum_s1;
CREATE TYPE enum_s1.status AS ENUM ('draft', 'live', 'archived');
CREATE TABLE enum_s1.docs (id INT PRIMARY KEY, st enum_s1.status NOT NULL DEFAULT 'draft');
INSERT INTO enum_s1.docs (id) VALUES (1);
INSERT INTO enum_s1.docs (id, st) VALUES (2, 'live'), (3, 'archived');
SELECT id, st FROM enum_s1.docs ORDER BY st;

-- @tx
SET LOCAL search_path TO enum_s1, public;
SELECT 'live'::status, enum_first(NULL::status), enum_last(NULL::status);
-- @end_tx

-- Transactional DDL rollback & SAVEPOINT
-- @tx
BEGIN;
CREATE TYPE enum_tx_tmp AS ENUM ('one', 'two');
SELECT 'one'::enum_tx_tmp;
SAVEPOINT sp1;
ALTER TYPE enum_tx_tmp RENAME VALUE 'one' TO 'uno';
SELECT enum_range(NULL::enum_tx_tmp);
ROLLBACK TO SAVEPOINT sp1;
SELECT enum_range(NULL::enum_tx_tmp);
ROLLBACK;
-- @end_tx

-- Verify rolled-back type does not exist
-- @sqlstate
SELECT 'one'::enum_tx_tmp;

-- View dependency & DROP TYPE RESTRICT (2BP01) vs CASCADE & IF EXISTS
CREATE VIEW enum_v_items AS SELECT id, mood FROM enum_items;
-- @sqlstate
DROP TYPE enum_mood_renamed;
-- @sqlstate
DROP TYPE enum_mood_renamed RESTRICT;
DROP TYPE enum_mood_renamed CASCADE;

-- Dependent table/view columns & tables were dropped or type is gone
DROP TYPE IF EXISTS enum_mood_renamed;
-- @sqlstate
DROP TYPE enum_does_not_exist;

-- Cleanup
DROP TABLE IF EXISTS enum_items;
DROP TABLE IF EXISTS enum_copy_t;
DROP TABLE IF EXISTS enum_alter_t;
DROP TYPE IF EXISTS enum_color;
DROP TYPE IF EXISTS enum_empty;
DROP TYPE IF EXISTS enum_quoted;
DROP SCHEMA IF EXISTS enum_s1 CASCADE;
