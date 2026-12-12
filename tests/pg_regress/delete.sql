-- Adapted from PostgreSQL pg_regress: refs/postgres/src/test/regress/sql/delete.sql
-- Covers filtered DELETE, large text payload deletion, 0-row DELETE, and full-table DELETE.

-- @skip[planned:ISS-bkqg]: SERIAL auto-increment primary key column
-- @skip[non-goal:delete-alias-using]: DELETE FROM tbl [AS] alias and DELETE ... USING join

DROP TABLE IF EXISTS pg_delete_test;
CREATE TABLE pg_delete_test (
    id BIGINT PRIMARY KEY,
    a BIGINT,
    b TEXT
);

INSERT INTO pg_delete_test (id, a, b) VALUES (1, 10, NULL);
INSERT INTO pg_delete_test (id, a, b) VALUES (2, 50, REPEAT('x', 10000));
INSERT INTO pg_delete_test (id, a, b) VALUES (3, 100, 'tail');
INSERT INTO pg_delete_test (id, a, b) VALUES (4, NULL, 'null_a');

DELETE FROM pg_delete_test WHERE a > 75;
SELECT id, a, CHAR_LENGTH(b) FROM pg_delete_test ORDER BY id;

-- Delete row with large 10KB text value
DELETE FROM pg_delete_test WHERE a > 25;
SELECT id, a, CHAR_LENGTH(b) FROM pg_delete_test ORDER BY id;

-- Delete matching 0 rows (including NULL comparison)
DELETE FROM pg_delete_test WHERE a = NULL;
SELECT id, a, CHAR_LENGTH(b) FROM pg_delete_test ORDER BY id;

-- Delete remaining rows
DELETE FROM pg_delete_test;
SELECT COUNT(*) FROM pg_delete_test;

DROP TABLE pg_delete_test;
