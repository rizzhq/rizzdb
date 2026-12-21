-- SQL: over pgwire every INSERT / UPDATE / DELETE statement is capped at a 16 MiB write set.
-- Any server config (also the defaults, no --query-memory-limit-mb). PostgreSQL has no such limit and
-- ADR-0081 / MS-0039 exit criterion 2 claim 10M-row INSERT ... SELECT and UPDATE work.
DROP TABLE IF EXISTS cap_src; DROP TABLE IF EXISTS cap_dst;
CREATE TABLE cap_src (id int PRIMARY KEY, k int, pad text);
CREATE TABLE cap_dst (id int PRIMARY KEY, k int, pad text);
-- ~66 bytes/row: 500k rows in one statement fails ...
INSERT INTO cap_src SELECT g, g % 1000, repeat('p', 40) || g::text FROM generate_series(1, 500000) g;
-- ... so load it in 100k-row statements
INSERT INTO cap_src SELECT g, g % 1000, repeat('p', 40) || g::text FROM generate_series(1, 100000) g;
INSERT INTO cap_src SELECT g, g % 1000, repeat('p', 40) || g::text FROM generate_series(100001, 200000) g;
INSERT INTO cap_src SELECT g, g % 1000, repeat('p', 40) || g::text FROM generate_series(200001, 300000) g;
INSERT INTO cap_src SELECT g, g % 1000, repeat('p', 40) || g::text FROM generate_series(300001, 400000) g;
SELECT count(*) FROM cap_src;
INSERT INTO cap_dst SELECT * FROM cap_src;                    -- 400k rows: fails
UPDATE cap_src SET pad = pad || repeat('z', 60);              -- fails
UPDATE cap_src SET k = k + 1;                                 -- small patch per row: works
BEGIN;
INSERT INTO cap_dst SELECT * FROM cap_src WHERE id <= 200000; -- works
INSERT INTO cap_dst SELECT * FROM cap_src WHERE id > 200000;  -- fails: the cap is per transaction write set
COMMIT;
SELECT count(*) FROM cap_dst;
