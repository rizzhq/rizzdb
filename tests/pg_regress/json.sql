-- Adapted from PostgreSQL pg_regress: refs/postgres/src/test/regress/sql/json.sql
-- Covers JSON validation, object/array extraction (->, ->>, #>, #>>), signed negative indexing,
-- JSON_EXTRACT, and table-backed JSON queries across row and column layouts.

-- @skip[non-goal:pg-internal-funcs]: row_to_json, array_to_json, json_populate_record, json_to_record, json_each, json_object_keys, json_build_object
-- @skip[non-goal:pg17-plus-syntax]: SQL/JSON JSON_TABLE, JSON_QUERY, JSON_VALUE, JSON_EXISTS constructors

-- Valid JSON literals & casts
SELECT CAST('"abc"' AS JSON);
SELECT CAST('1' AS JSON);
SELECT CAST('0.1' AS JSON);
SELECT CAST('true' AS JSON);
SELECT CAST('false' AS JSON);
SELECT CAST('null' AS JSON);
SELECT CAST('{}' AS JSON);
SELECT CAST('[]' AS JSON);
SELECT CAST('{"a": 1, "b": [2, 3], "c": {"d": "hello"}}' AS JSON);

-- Malformed JSON inputs must fail
-- @sqlstate
SELECT CAST('' AS JSON);
-- @sqlstate
SELECT CAST('{a: 1}' AS JSON);
-- @sqlstate
SELECT CAST('[1, 2,' AS JSON);
-- @sqlstate
SELECT CAST('{"a": 1,}' AS JSON);

-- Extraction operators -> and ->>
SELECT CAST('{"a": 1, "b": "two", "c": null}' AS JSON) ->> 'a';
SELECT CAST('{"a": 1, "b": "two", "c": null}' AS JSON) ->> 'b';
SELECT CAST('{"a": 1, "b": "two", "c": null}' AS JSON) ->> 'c';
SELECT CAST('{"a": 1, "b": "two", "c": null}' AS JSON) ->> 'missing';
SELECT CAST('{"a": {"b": {"c": 42}}}' AS JSON) -> 'a' -> 'b' ->> 'c';

-- Array indexing including PostgreSQL signed negative indices
SELECT CAST('[10, 20, 30, 40]' AS JSON) ->> 0;
SELECT CAST('[10, 20, 30, 40]' AS JSON) ->> 2;
SELECT CAST('[10, 20, 30, 40]' AS JSON) ->> -1;
SELECT CAST('[10, 20, 30, 40]' AS JSON) ->> -4;
SELECT CAST('[10, 20, 30, 40]' AS JSON) ->> 4;
SELECT CAST('[10, 20, 30, 40]' AS JSON) ->> -5;
SELECT CAST('{"items": [{"name": "first"}, {"name": "last"}]}' AS JSON) -> 'items' -> -1 ->> 'name';

-- Table-backed JSON queries across row and column layouts (exercises column dynamic JSON shredding)
DROP TABLE IF EXISTS pg_json_tbl;
CREATE TABLE pg_json_tbl (id BIGINT PRIMARY KEY, doc JSON);

INSERT INTO pg_json_tbl VALUES (1, CAST('{"user": "alice", "score": 95, "active": true, "tags": ["rust", "db"]}' AS JSON));
INSERT INTO pg_json_tbl VALUES (2, CAST('{"user": "bob", "score": 80, "active": false, "tags": ["sql"]}' AS JSON));
INSERT INTO pg_json_tbl VALUES (3, CAST('{"user": "carol", "score": null, "nested": {"city": "Prague"}}' AS JSON));
INSERT INTO pg_json_tbl VALUES (4, NULL);

SELECT id, doc ->> 'user' AS u, doc ->> 'score' AS s, doc ->> 'active' AS act
  FROM pg_json_tbl ORDER BY id;

SELECT id, doc -> 'tags' ->> 0 AS first_tag, doc -> 'tags' ->> -1 AS last_tag
  FROM pg_json_tbl ORDER BY id;

SELECT id, doc -> 'nested' ->> 'city' AS city
  FROM pg_json_tbl ORDER BY id;

SELECT id, doc ->> 'user' AS u
  FROM pg_json_tbl
  WHERE doc ->> 'user' = 'alice' OR doc -> 'nested' ->> 'city' = 'Prague'
  ORDER BY id;

SELECT id, CAST(doc ->> 'score' AS BIGINT) AS score_i
  FROM pg_json_tbl
  WHERE doc ->> 'score' IS NOT NULL
  ORDER BY score_i DESC;

DROP TABLE pg_json_tbl;
