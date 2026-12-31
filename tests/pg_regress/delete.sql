-- Adapted from PostgreSQL pg_regress: refs/postgres/src/test/regress/sql/delete.sql
-- Covers filtered DELETE, large text payload deletion, 0-row DELETE, and full-table DELETE.

DROP TABLE IF EXISTS pg_delete_test;
DROP TABLE IF EXISTS pg_delete_src;
CREATE TABLE pg_delete_test (
    id BIGINT PRIMARY KEY,
    a BIGINT,
    b TEXT
);
CREATE TABLE pg_delete_src (
    id BIGINT PRIMARY KEY,
    min_a BIGINT
);

INSERT INTO pg_delete_test (id, a, b) VALUES (1, 10, NULL);
INSERT INTO pg_delete_test (id, a, b) VALUES (2, 50, REPEAT('x', 10000));
INSERT INTO pg_delete_test (id, a, b) VALUES (3, 100, 'tail');
INSERT INTO pg_delete_test (id, a, b) VALUES (4, NULL, 'null_a');
INSERT INTO pg_delete_test (id, a, b) VALUES (5, 20, 'alias_del');
INSERT INTO pg_delete_test (id, a, b) VALUES (6, 30, 'using_del');
INSERT INTO pg_delete_src (id, min_a) VALUES (6, 25);

DELETE FROM pg_delete_test AS d WHERE d.id = 5 AND d.a = 20;
DELETE FROM pg_delete_test AS d USING pg_delete_src AS s WHERE d.id = s.id AND d.a >= s.min_a;
SELECT id, a, CHAR_LENGTH(b) FROM pg_delete_test ORDER BY id;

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

DROP TABLE pg_delete_src;
DROP TABLE pg_delete_test;
