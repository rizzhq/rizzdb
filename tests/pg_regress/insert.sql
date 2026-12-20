-- Adapted from PostgreSQL pg_regress: refs/postgres/src/test/regress/sql/insert.sql
-- Covers single/multi-row INSERT, column permutation, DEFAULT VALUES, INSERT ... SELECT,
-- expression values, type coercion, and error atomicity.

-- @skip[planned:ISS-0020]: partitioned table routing (CREATE TABLE ... PARTITION BY)
-- @skip[planned:ISS-bkqg]: array column subscript assignments and generated/identity sequences
-- @skip[non-goal:trigger]: BEFORE/AFTER INSERT triggers

DROP TABLE IF EXISTS pg_insert_src;
DROP TABLE IF EXISTS pg_insert_tbl;

CREATE TABLE pg_insert_tbl (
    id BIGINT PRIMARY KEY,
    col1 BIGINT DEFAULT 10,
    col2 TEXT DEFAULT 'def',
    col3 NUMERIC(10, 2) DEFAULT 0.00
);

-- Basic single and multi-row inserts, column reordering, defaults
INSERT INTO pg_insert_tbl (id, col1, col2, col3) VALUES (1, 1, 'a', 1.25);
INSERT INTO pg_insert_tbl (col2, id) VALUES ('b', 2);
INSERT INTO pg_insert_tbl (id, col1, col2, col3) VALUES
    (3, DEFAULT, 'c', 3.50),
    (4, 40, DEFAULT, DEFAULT),
    (5, 10 + 5, UPPER('mix'), 2.00 * 3);

SELECT id, col1, col2, col3 FROM pg_insert_tbl ORDER BY id;

-- Multi-row INSERT atomicity: failure on later row rolls back entire statement
-- @sqlstate
INSERT INTO pg_insert_tbl (id, col1, col2, col3) VALUES
    (6, 60, 'should_not_commit', 6.00),
    (1, 99, 'pk_conflict', 9.00);
SELECT id, col1, col2, col3 FROM pg_insert_tbl ORDER BY id;

-- Column count / unknown column errors
-- @sqlstate
INSERT INTO pg_insert_tbl (id, col1) VALUES (7, 1, 2);
-- @sqlstate
INSERT INTO pg_insert_tbl (id, no_such_col) VALUES (7, 1);

-- INSERT ... SELECT (including self-insert and filtered/aggregated insert)
CREATE TABLE pg_insert_src (id BIGINT PRIMARY KEY, n BIGINT, label TEXT);
INSERT INTO pg_insert_src VALUES (10, 100, 'ten'), (11, 110, 'eleven'), (12, 120, NULL);

INSERT INTO pg_insert_tbl (id, col1, col2, col3)
  SELECT id, n * 2, COALESCE(label, 'none'), CAST(n AS NUMERIC(10, 2)) / 10
  FROM pg_insert_src
  WHERE id >= 10
  ORDER BY id;

-- Self-insert reading snapshot before writing new rows
INSERT INTO pg_insert_tbl (id, col1, col2, col3)
  SELECT id + 100, col1 + 1, col2 || '_copy', col3
  FROM pg_insert_tbl
  WHERE id <= 2;

-- Scalar subqueries in INSERT ... VALUES (uncorrelated and empty -> NULL)
INSERT INTO pg_insert_tbl (id, col1, col2, col3) VALUES
    (200, (SELECT MAX(n) FROM pg_insert_src), (SELECT label FROM pg_insert_src WHERE id = 10), 1.50),
    (201, (SELECT n FROM pg_insert_src WHERE id = 999), 'empty_sub', 2.50);

SELECT id, col1, col2, col3 FROM pg_insert_tbl ORDER BY id;

DROP TABLE pg_insert_src;
DROP TABLE pg_insert_tbl;
