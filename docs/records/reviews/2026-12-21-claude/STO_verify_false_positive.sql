-- STO: VERIFY DATABASE reports FAILED / index_mismatch on a healthy database.
-- Run: rizzdb-server --data <fresh dir> --listen 127.0.0.1:<port> --allow-maintenance
--      psql -h 127.0.0.1 -p <port> -U x -d x -At -f STO_verify_false_positive.sql
-- (a) full-text index that covers a JSON column (the user guide's own example shape)
CREATE TABLE vf (id BIGINT PRIMARY KEY, name TEXT, specs JSONB);
CREATE INDEX vf_ft ON vf USING FULLTEXT (name, specs);
INSERT INTO vf VALUES (1, 'oled laptop', '{"panel":"oled"}'), (2, 'plain laptop', '{"panel":"ips"}'), (3, 'tablet', '{"note":"oled"}');
SELECT 'fts oled ids', id FROM vf WHERE fts_match('oled') ORDER BY id;          -- 1 and 3: correct
SELECT 'scan oled ids', id FROM vf WHERE name LIKE '%oled%' OR specs::text LIKE '%oled%' ORDER BY id;
VERIFY DATABASE;                                                                  -- FAILED: expected 1
-- (b) JSON path bitmap index over a path that holds both the number 2 and the string "2"
CREATE TABLE vj (id BIGINT PRIMARY KEY, j JSONB);
CREATE INDEX vj_jb ON vj USING BITMAP (j);
INSERT INTO vj VALUES (1, '{"n":2}'), (2, '{"n":"2"}'), (3, '{"n":3}');
SELECT 'json n=2 ids', id FROM vj WHERE j->>'n' = '2' ORDER BY id;               -- 1 and 2: correct
VERIFY DATABASE;                                                                  -- FAILED again
-- (c) documented JSON-path bitmap syntax (docs/user-guide.md, docs/postgresql-compatibility.md)
CREATE INDEX vj_doc ON vj USING BITMAP (j.n);                                     -- parse error
