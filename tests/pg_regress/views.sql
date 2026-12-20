-- Adapted from PostgreSQL pg_regress: views.sql
-- Covers CREATE [OR REPLACE] VIEW, explicit column lists, view-on-view nesting,
-- DROP VIEW [IF EXISTS] [CASCADE | RESTRICT], transactional DDL rollback,
-- and pg_catalog / information_schema view introspection.

-- @skip[non-goal:updatable-views]: INSERT/UPDATE/DELETE through auto-updatable views and WITH CHECK OPTION

DROP VIEW IF EXISTS v_top_items CASCADE;
DROP VIEW IF EXISTS v_active_items CASCADE;
DROP TABLE IF EXISTS view_items;

CREATE TABLE view_items (
    id BIGINT PRIMARY KEY,
    cat TEXT NOT NULL,
    price NUMERIC(10, 2) NOT NULL,
    active BOOLEAN NOT NULL
);

INSERT INTO view_items VALUES
    (1, 'books', 12.50, TRUE),
    (2, 'books', 25.00, FALSE),
    (3, 'games', 59.99, TRUE),
    (4, 'games', 19.99, TRUE),
    (5, 'music', 9.99, TRUE);

-- Basic CREATE VIEW and querying with WHERE / ORDER BY
CREATE VIEW v_active_items AS
    SELECT id, cat, price FROM view_items WHERE active = TRUE;

SELECT id, cat, price FROM v_active_items ORDER BY id;
SELECT cat, COUNT(*) AS cnt, SUM(price) AS total FROM v_active_items GROUP BY cat ORDER BY cat;

-- Explicit column name list (full and prefix rename)
CREATE VIEW v_named(item_id, category) AS
    SELECT id, cat, price FROM view_items WHERE active = TRUE;
SELECT item_id, category, price FROM v_named ORDER BY item_id;

-- View referencing another view
CREATE VIEW v_top_items AS
    SELECT id, cat, price FROM v_active_items WHERE price >= 15.00;
SELECT id, cat, price FROM v_top_items ORDER BY id;

-- Catalog introspection (pg_class, pg_views, information_schema.tables/views/columns)
SELECT relname, relkind, relnatts
  FROM pg_catalog.pg_class
  WHERE relname IN ('view_items', 'v_active_items', 'v_top_items')
  ORDER BY relname;

SELECT schemaname, viewname
  FROM pg_catalog.pg_views
  WHERE viewname IN ('v_active_items', 'v_top_items', 'v_named')
  ORDER BY viewname;

SELECT table_name, table_type
  FROM information_schema.tables
  WHERE table_name IN ('view_items', 'v_active_items', 'v_top_items')
  ORDER BY table_name;

SELECT table_name, column_name, ordinal_position
  FROM information_schema.columns
  WHERE table_name = 'v_named'
  ORDER BY ordinal_position;

SELECT table_name
  FROM information_schema.views
  WHERE table_name IN ('v_active_items', 'v_top_items')
  ORDER BY table_name;

-- CREATE OR REPLACE VIEW: append trailing column while preserving existing columns
CREATE OR REPLACE VIEW v_active_items AS
    SELECT id, cat, price, price * 2 AS doubled FROM view_items WHERE active = TRUE;
SELECT id, cat, price, doubled FROM v_active_items ORDER BY id;

-- Dependent view continues to work after OR REPLACE
SELECT id, cat, price FROM v_top_items ORDER BY id;

-- Negative tests: duplicate view, invalid OR REPLACE (type/name/drop), table collision
CREATE VIEW v_active_items AS SELECT 1 AS x;
CREATE OR REPLACE VIEW v_active_items AS SELECT id, cat FROM view_items;
CREATE OR REPLACE VIEW v_active_items AS SELECT id, price AS cat, price FROM view_items;
CREATE TABLE v_active_items (id BIGINT PRIMARY KEY);
DROP VIEW view_items;

-- Transactional DDL: CREATE VIEW rolled back leaves catalog untouched
BEGIN;
CREATE VIEW v_temp_tx AS SELECT id FROM view_items;
SELECT id FROM v_temp_tx ORDER BY id;
ROLLBACK;
SELECT id FROM v_temp_tx;

-- DROP VIEW dependency enforcement: RESTRICT fails while CASCADE drops dependent views
DROP VIEW v_active_items;
DROP VIEW v_active_items CASCADE;
SELECT id FROM v_top_items;

DROP VIEW IF EXISTS v_named, v_nonexistent;
DROP TABLE view_items;
