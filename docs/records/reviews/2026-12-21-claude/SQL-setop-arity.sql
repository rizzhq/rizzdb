-- SQL: UNION / INTERSECT / EXCEPT branches with different column counts are not rejected.
-- PostgreSQL: ERROR 42601 "each UNION query must have the same number of columns" for all of these.
DROP TABLE IF EXISTS so1; DROP TABLE IF EXISTS so2;
CREATE TABLE so1 (id int primary key, a int);
CREATE TABLE so2 (id int primary key, a int, secret text);
INSERT INTO so1 VALUES (1, 10), (2, 20);
INSERT INTO so2 VALUES (1, 10, 's1'), (3, 30, 's3');
-- (1) right branch wider: extra columns silently dropped, query "succeeds"
SELECT 1 UNION SELECT 2, 3;
SELECT id, a FROM so1 UNION ALL SELECT id, a, secret FROM so2 ORDER BY 1;
-- (2) INTERSECT / EXCEPT compare only the left arm's prefix -> wrong set results instead of an error
SELECT id, a FROM so1 INTERSECT SELECT id, a, secret FROM so2;
SELECT id, a FROM so1 EXCEPT SELECT * FROM so2 ORDER BY 1;
SELECT 1, 2 EXCEPT ALL SELECT 1, 2, 3;
-- (3) left branch wider: executor panic (rizzdb-exec/src/select.rs:479, slice index out of range),
--     reported to the client as XX000 "internal error during statement execution"
SELECT 1 AS a, 'x' AS b UNION SELECT 2;
SELECT 1, 2 INTERSECT SELECT 1;
SELECT * FROM (SELECT id, a FROM so1 UNION ALL SELECT id FROM so2) s;
WITH c AS (SELECT 1, 2 UNION SELECT 3) SELECT * FROM c;
-- (4) VALUES rows of different lengths are accepted (PG: "VALUES lists must all be the same length")
INSERT INTO so1 VALUES (5, 50), (6);
SELECT * FROM so1 ORDER BY id;
SELECT 1;  -- connection still usable
