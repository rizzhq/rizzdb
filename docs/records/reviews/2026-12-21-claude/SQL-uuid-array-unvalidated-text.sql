-- SQL: uuid and array columns accept any text-typed expression without validation or
-- canonicalisation (INSERT VALUES / INSERT..SELECT / UPDATE / ON CONFLICT). Only bare string
-- literals are parsed. PostgreSQL rejects every write below with 42804
-- (column "u" is of type uuid but expression is of type text) or 22P02.
DROP TABLE IF EXISTS uq; DROP TABLE IF EXISTS src;
CREATE TABLE uq (id uuid PRIMARY KEY, alt uuid UNIQUE, note text);
CREATE TABLE src (t text);
INSERT INTO src VALUES ('A0EEBC99-9C0B-4EF8-BB6D-6BB9BD380A11'), ('definitely not a uuid');
INSERT INTO uq VALUES ('a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11', 'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11', 'canonical literal');
-- (1) same UUID again, as text in upper case: PRIMARY KEY and UNIQUE both let it through
INSERT INTO uq SELECT t, t, 'dup via INSERT..SELECT of a text column' FROM src WHERE t LIKE 'A0%';
-- (2) garbage in a uuid PRIMARY KEY
INSERT INTO uq SELECT t, NULL, 'garbage' FROM src WHERE t LIKE 'def%';
INSERT INTO uq VALUES ('x' || 'y', NULL, 'garbage via expression');
UPDATE uq SET alt = note::text WHERE note = 'garbage';
SELECT id, alt, pg_typeof(id), note FROM uq ORDER BY note;
SELECT count(*) AS rows_with_that_uuid FROM uq WHERE id = 'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11';   -- PG semantics: 2 rows hold this UUID, PK says impossible
SELECT count(*), count(DISTINCT id) FROM uq WHERE upper(id::text) = 'A0EEBC99-9C0B-4EF8-BB6D-6BB9BD380A11';

-- (3) arrays: `||` is text concatenation, and the resulting text is stored in the array column
DROP TABLE IF EXISTS tags;
CREATE TABLE tags (id int PRIMARY KEY, xs int[], ts text[]);
INSERT INTO tags VALUES (1, '{1,2,3}', '{a,b}'), (2, '{4}', '{c}');
SELECT ARRAY[1,2] || 3 AS append, ARRAY[1,2] || ARRAY[3] AS concat, pg_typeof(ARRAY[1,2] || 3);   -- PG: {1,2,3}, {1,2,3}, integer[]
UPDATE tags SET xs = xs || 4, ts = ts || 'c' WHERE id = 1;                                       -- PG: {1,2,3,4}, {a,b,c}
INSERT INTO tags VALUES (3, ARRAY['x','y'], ARRAY[1,2]);                                          -- PG: 42804
INSERT INTO tags VALUES (4, 'no' || 'array', NULL);                                               -- PG: 42804
SELECT * FROM tags ORDER BY id;
-- the poisoned rows now break every array expression over the table
SELECT id FROM tags WHERE 4 = ANY(xs);
SELECT id, array_length(xs, 1) FROM tags ORDER BY id;
SELECT id, unnest(ts) FROM tags;
