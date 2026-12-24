-- SQL: a persisted view silently mislabels / mis-types columns after ALTER TABLE on its base table.
-- PostgreSQL refuses the DROP COLUMN / DROP TABLE (2BP01) because the view depends on it, and a
-- `SELECT *` view keeps exactly the columns it had when created.
DROP VIEW IF EXISTS v1; DROP VIEW IF EXISTS v3; DROP TABLE IF EXISTS vt;
CREATE TABLE vt (id int primary key, a int, b text);
INSERT INTO vt VALUES (1, 10, 'x'), (2, 20, 'y');
CREATE VIEW v1 AS SELECT * FROM vt;
CREATE VIEW v3 (k, amount, label) AS SELECT id, a, b FROM vt;
ALTER TABLE vt ADD COLUMN c int DEFAULT 5;
SELECT * FROM v1 ORDER BY id;          -- PG: 3 columns (id, a, b); RizzDB: 4
ALTER TABLE vt DROP COLUMN a;          -- PG: ERROR 2BP01 (view v1/v3 depend on column a)
SELECT * FROM v1 ORDER BY id;          -- RizzDB: header (id, a, b) over data of (id, b, c)
SELECT a, pg_typeof(a), b, pg_typeof(b) FROM v1 ORDER BY id;
SELECT sum(b) FROM v1;                 -- "b" was text at CREATE VIEW time, now sums column c
SELECT column_name, data_type FROM information_schema.columns WHERE table_name = 'v1' ORDER BY ordinal_position;
SELECT * FROM v3;                      -- broken view: runtime error
ALTER TABLE vt ADD COLUMN a text DEFAULT 'new-a';
SELECT * FROM v3 ORDER BY k;           -- v3.amount (int at creation) silently becomes text 'new-a'
SELECT * FROM v1 ORDER BY id;
DROP TABLE vt;                         -- PG: ERROR 2BP01
CREATE TABLE vt (id text primary key, a bool, b float8);
INSERT INTO vt VALUES ('k', true, 1.5);
SELECT * FROM v3;                      -- view silently re-binds to the unrelated new table
