-- Differential PostgreSQL 19 test suite for JSONB operators, scalar functions,
-- aggregates, and set-returning functions across row and column storage.

-- =============================================================================
-- 1. Path extraction operators: #>, #>>, jsonb_extract_path, jsonb_extract_path_text
-- =============================================================================
SELECT '{"a":{"b":[10,20,{"c":"ok"}]}}'::jsonb #> '{a,b,2,c}';
SELECT '{"a":{"b":[10,20,{"c":"ok"}]}}'::jsonb #>> '{a,b,2,c}';
SELECT '{"a":{"b":[10,20,{"c":"ok"}]}}'::jsonb #> ARRAY['a','b','-1','c'];
SELECT '{"a":{"b":[10,20,{"c":"ok"}]}}'::jsonb #>> ARRAY['a','b','-1','c'];
SELECT '{"a":{"b":[10,20,30]}}'::jsonb #>> '{a,b,-3}';
SELECT '{"a":{"b":[10,20,30]}}'::jsonb #>> '{a,b,-4}';
SELECT '{"a":{"b":[10,20,30]}}'::jsonb #>> '{a,b,3}';
SELECT '{"a":{"b":[10,20,30]}}'::jsonb #>> '{a,b,notanint}';
SELECT '{"a":1}'::jsonb #> '{}';
SELECT ('{"a":1}'::jsonb #>> '{}')::jsonb;
SELECT '"hello"'::jsonb #> '{}';
SELECT '"hello"'::jsonb #>> '{}';
SELECT 'null'::jsonb #> '{}';
SELECT 'null'::jsonb #>> '{}';
SELECT '{"a":null}'::jsonb #> '{a}';
SELECT '{"a":null}'::jsonb #>> '{a}';
SELECT ('{"a":null}'::jsonb #> '{a}') IS NULL, ('{"a":null}'::jsonb #>> '{a}') IS NULL;
SELECT '{"a":{"b":1}}'::jsonb #> ARRAY['a', NULL];
SELECT '{"a":{"b":1}}'::jsonb #>> ARRAY['a', NULL];
SELECT '{"a":1}'::jsonb #> NULL;
SELECT NULL::jsonb #> '{a}';

-- Variadic jsonb_extract_path / jsonb_extract_path_text / json_extract_path[_text]
SELECT jsonb_extract_path('{"f2":{"f3":1},"f4":{"f5":99,"f6":"foo"}}'::jsonb, 'f4', 'f6');
SELECT jsonb_extract_path_text('{"f2":{"f3":1},"f4":{"f5":99,"f6":"foo"}}'::jsonb, 'f4', 'f6');
SELECT jsonb_extract_path('{"a":[10,20,30]}'::jsonb, 'a', '-1');
SELECT jsonb_extract_path_text('{"a":[10,20,30]}'::jsonb, 'a', '-1');
SELECT jsonb_extract_path('{"a":1}'::jsonb);
SELECT jsonb_extract_path_text('{"a":null}'::jsonb, 'a');
SELECT jsonb_extract_path('{"a":1}'::jsonb, NULL);
SELECT json_extract_path('{"a":{"b":42}}'::json, 'a', 'b');
SELECT json_extract_path_text('{"a":{"b":42}}'::json, 'a', 'b');

-- =============================================================================
-- 2. Containment operators: @>, <@ (JSONB + SQL arrays)
-- =============================================================================
SELECT '{"a":1,"b":2,"c":{"d":3,"e":4}}'::jsonb @> '{"b":2,"c":{"d":3}}'::jsonb;
SELECT '{"a":1,"b":2}'::jsonb @> '{"a":1,"b":3}'::jsonb;
SELECT '{"a":1,"b":2}'::jsonb <@ '{"a":1,"b":2,"c":3}'::jsonb;
SELECT '{"a":1,"b":2}'::jsonb <@ '{"a":1}'::jsonb;
SELECT '[1,2,3]'::jsonb @> '[3,1]'::jsonb;
SELECT '[1,2,3]'::jsonb @> '[1,1,2]'::jsonb;
SELECT '[1,2,3]'::jsonb @> '[4]'::jsonb;
SELECT '[1,2,3]'::jsonb @> '2'::jsonb;
SELECT '2'::jsonb @> '[2]'::jsonb;
SELECT '2'::jsonb <@ '[1,2,3]'::jsonb;
SELECT '[{"a":1}]'::jsonb @> '{"a":1}'::jsonb;
SELECT '[{"a":1,"b":2}]'::jsonb @> '[{"a":1}]'::jsonb;
SELECT '{"a":[1,2]}'::jsonb @> '{"a":1}'::jsonb;
SELECT '{"a":[1,2]}'::jsonb @> '{"a":[1]}'::jsonb;
SELECT '{"a":[1,2]}'::jsonb @> '{"a":[2,1]}'::jsonb;
-- Exact arbitrary-precision number equivalence in JSONB containment
SELECT '{"n":1}'::jsonb @> '{"n":1.0}'::jsonb;
SELECT '{"n":1.00}'::jsonb @> '{"n":1e0}'::jsonb;
SELECT '{"n":0}'::jsonb @> '{"n":-0.0}'::jsonb;
SELECT '{"n":9007199254740992}'::jsonb @> '{"n":9007199254740993}'::jsonb;
SELECT '{"n":9007199254740993}'::jsonb @> '{"n":9007199254740993}'::jsonb;
SELECT 'null'::jsonb @> 'null'::jsonb;
SELECT '[null]'::jsonb @> 'null'::jsonb;
SELECT 'true'::jsonb @> 'true'::jsonb;
SELECT 'true'::jsonb @> 'false'::jsonb;
SELECT '{"a":1}'::jsonb @> NULL::jsonb;
-- SQL array containment @> / <@
SELECT ARRAY[1,2,3] @> ARRAY[3,1];
SELECT ARRAY[1,2,3] @> ARRAY[1,4];
SELECT ARRAY[1,2] <@ ARRAY[3,2,1];
SELECT ARRAY[1, NULL] @> ARRAY[NULL::int];
SELECT ARRAY[1,2] @> ARRAY[]::int[];
SELECT ARRAY[]::int[] <@ ARRAY[1,2];

-- =============================================================================
-- 3. Key / element existence operators: ?, ?|, ?&
-- =============================================================================
SELECT '{"a":1,"b":2}'::jsonb ? 'a';
SELECT '{"a":1,"b":2}'::jsonb ? 'c';
SELECT '{"a":null}'::jsonb ? 'a';
SELECT '["a","b",1,true,null]'::jsonb ? 'a';
SELECT '["a","b",1,true,null]'::jsonb ? '1';
SELECT '"foo"'::jsonb ? 'foo';
SELECT '"foo"'::jsonb ? 'bar';
SELECT '123'::jsonb ? '123';
SELECT 'true'::jsonb ? 'true';
SELECT 'null'::jsonb ? 'null';
SELECT '{"a":1,"b":2}'::jsonb ?| ARRAY['b','c'];
SELECT '{"a":1,"b":2}'::jsonb ?| ARRAY['x','y'];
SELECT '{"a":1,"b":2}'::jsonb ?| '{b,z}';
SELECT '{"a":1,"b":2}'::jsonb ?| ARRAY[NULL, 'a'];
SELECT '{"a":1,"b":2}'::jsonb ?| ARRAY[NULL::text];
SELECT '{"a":1,"b":2}'::jsonb ?| ARRAY[]::text[];
SELECT '{"a":1,"b":2}'::jsonb ?& ARRAY['a','b'];
SELECT '{"a":1,"b":2}'::jsonb ?& ARRAY['a','c'];
SELECT '{"a":1,"b":2}'::jsonb ?& '{a,b}';
SELECT '{"a":1,"b":2}'::jsonb ?& ARRAY['a', NULL];
SELECT '{"a":1,"b":2}'::jsonb ?& ARRAY[]::text[];
SELECT '["a","b"]'::jsonb ?& ARRAY['a','b'];
SELECT '["a","b"]'::jsonb ?| ARRAY['c','b'];
SELECT '{"a":1}'::jsonb ? NULL;

-- =============================================================================
-- 4. Concatenation operator: ||
-- =============================================================================
SELECT '{"a":1,"b":2}'::jsonb || '{"b":20,"c":3}'::jsonb;
SELECT '[1,2]'::jsonb || '[3,4]'::jsonb;
SELECT '[1,2]'::jsonb || '3'::jsonb;
SELECT '1'::jsonb || '[2,3]'::jsonb;
SELECT '1'::jsonb || '2'::jsonb;
SELECT '{"a":1}'::jsonb || '[2,3]'::jsonb;
SELECT '[1,2]'::jsonb || '{"a":3}'::jsonb;
SELECT '{"a":1}'::jsonb || '2'::jsonb;
SELECT '"x"'::jsonb || '{"a":1}'::jsonb;
SELECT '[]'::jsonb || '[]'::jsonb;
SELECT '{}'::jsonb || '{}'::jsonb;
SELECT '{"a":1}'::jsonb || NULL::jsonb;

-- =============================================================================
-- 5. Deletion operators: - (text, text[], int) and #- (path)
-- =============================================================================
SELECT '{"a":1,"b":2,"c":3}'::jsonb - 'b';
SELECT '{"a":1,"b":2}'::jsonb - 'missing';
SELECT '["a","b","a","c",1]'::jsonb - 'a';
SELECT '{"a":1,"b":2,"c":3}'::jsonb - ARRAY['a','c'];
SELECT '{"a":1,"b":2,"c":3}'::jsonb - ARRAY['a', NULL, 'missing'];
SELECT '["a","b","c","b"]'::jsonb - ARRAY['b','d'];
SELECT '[10,20,30,40]'::jsonb - 1;
SELECT '[10,20,30,40]'::jsonb - 0;
SELECT '[10,20,30,40]'::jsonb - -1;
SELECT '[10,20,30,40]'::jsonb - -4;
SELECT '[10,20,30,40]'::jsonb - 5;
SELECT '[10,20,30,40]'::jsonb - -5;
SELECT '{"a":1}'::jsonb - NULL::text;
SELECT '{"a":1}'::jsonb - NULL::text[];
SELECT '[1,2]'::jsonb - NULL::int;
-- Error cases for -
-- @sqlstate
SELECT '{"a":1}'::jsonb - 0;
-- @sqlstate
SELECT '123'::jsonb - 'a';
-- @sqlstate
SELECT '"hi"'::jsonb - 0;

-- #- path deletion
SELECT '{"a":{"b":1,"c":2},"d":3}'::jsonb #- '{a,b}';
SELECT '{"a":[10,20,30]}'::jsonb #- '{a,1}';
SELECT '{"a":[10,20,30]}'::jsonb #- '{a,-1}';
SELECT '{"a":[10,20,30]}'::jsonb #- '{a,9}';
SELECT '{"a":[10,20,30]}'::jsonb #- '{missing,x}';
SELECT '{"a":1}'::jsonb #- '{}';
SELECT '{"a":1}'::jsonb #- NULL;
-- @sqlstate
SELECT '123'::jsonb #- '{a}';
-- @sqlstate
SELECT '{"a":{"b":1}}'::jsonb #- ARRAY['a', NULL];
-- @sqlstate
SELECT '[1,2,3]'::jsonb #- '{notanint}';

-- =============================================================================
-- 6. Scalar functions: typeof, array_length, set, strip_nulls, build_*, to_json*
-- =============================================================================
SELECT jsonb_typeof('{"a":1}'::jsonb), jsonb_typeof('[1,2]'::jsonb),
       jsonb_typeof('"hi"'::jsonb), jsonb_typeof('123.4'::jsonb),
       jsonb_typeof('true'::jsonb), jsonb_typeof('null'::jsonb),
       jsonb_typeof(NULL::jsonb);
SELECT json_typeof('{"a":1}'::json), json_typeof('[1]'::json), json_typeof('null'::json);

SELECT jsonb_array_length('[]'::jsonb), jsonb_array_length('[1,2,3]'::jsonb), jsonb_array_length(NULL::jsonb);
SELECT json_array_length('[10,20]'::json);
-- @sqlstate
SELECT jsonb_array_length('{"a":1}'::jsonb);
-- @sqlstate
SELECT jsonb_array_length('123'::jsonb);

-- jsonb_set
SELECT jsonb_set('{"a":1,"b":2}'::jsonb, '{b}', '20'::jsonb);
SELECT jsonb_set('{"a":1}'::jsonb, '{b}', '20'::jsonb);
SELECT jsonb_set('{"a":1}'::jsonb, '{b}', '20'::jsonb, false);
SELECT jsonb_set('{"a":{"b":1}}'::jsonb, '{a,c}', '2'::jsonb, true);
SELECT jsonb_set('{"a":{"b":1}}'::jsonb, '{a,c}', '2'::jsonb, false);
SELECT jsonb_set('{"a":1}'::jsonb, '{missing,c}', '2'::jsonb, true);
SELECT jsonb_set('[10,20,30]'::jsonb, '{1}', '99'::jsonb);
SELECT jsonb_set('[10,20,30]'::jsonb, '{-1}', '99'::jsonb);
SELECT jsonb_set('[10,20,30]'::jsonb, '{10}', '99'::jsonb, true);
SELECT jsonb_set('[10,20,30]'::jsonb, '{10}', '99'::jsonb, false);
SELECT jsonb_set('[10,20,30]'::jsonb, '{-10}', '99'::jsonb, true);
SELECT jsonb_set('[10,20,30]'::jsonb, '{-10}', '99'::jsonb, false);
SELECT jsonb_set('{"a":1}'::jsonb, '{}', '99'::jsonb);
SELECT jsonb_set('{"a":1}'::jsonb, '{a}', NULL::jsonb);
SELECT jsonb_set('{"a":1}'::jsonb, '{a}', 'null'::jsonb);
-- @sqlstate
SELECT jsonb_set('123'::jsonb, '{a}', '1'::jsonb);
-- @sqlstate
SELECT jsonb_set('{"a":1}'::jsonb, ARRAY['a', NULL], '1'::jsonb);
-- @sqlstate
SELECT jsonb_set('[1,2]'::jsonb, '{notanint}', '1'::jsonb);

-- jsonb_strip_nulls / json_strip_nulls
SELECT jsonb_strip_nulls('{"a":1,"b":null,"c":{"d":null,"e":2},"f":[1,null,{"g":null,"h":3}]}'::jsonb);
SELECT jsonb_strip_nulls('{"a":1,"b":null,"f":[1,null,{"g":null,"h":3}]}'::jsonb, true);
SELECT jsonb_strip_nulls('[{"a":null}, null, 1]'::jsonb);
SELECT jsonb_strip_nulls('[{"a":null}, null, 1]'::jsonb, true);
SELECT jsonb_strip_nulls('null'::jsonb);
SELECT jsonb_strip_nulls(NULL::jsonb);
SELECT json_strip_nulls('{"a":1,"b":null}'::json);

-- jsonb_build_object / json_build_object / jsonb_build_array / json_build_array
SELECT jsonb_build_object();
SELECT jsonb_build_object('a', 1, 'b', 'two', 'c', true, 'd', NULL, 'e', ARRAY[1,2]);
SELECT json_build_object('x', 10, 'y', NULL);
-- @sqlstate
SELECT jsonb_build_object('a');
-- @sqlstate
SELECT jsonb_build_object(NULL, 1);

SELECT jsonb_build_array();
SELECT jsonb_build_array(1, 'two', true, NULL, '{"k":1}'::jsonb, ARRAY[1,2]);
SELECT json_build_array(1, NULL, 'z');

-- to_jsonb / to_json across SQL data types (including session TimeZone)
SET TIME ZONE 'UTC';
SELECT to_jsonb(true), to_jsonb(false), to_jsonb(42::smallint), to_jsonb(42::int), to_jsonb(42::bigint);
SELECT to_jsonb(1.5::float8), to_jsonb(123.45::numeric), to_jsonb('hello "world"'::text);
SELECT to_jsonb(DATE '2026-01-15'), to_jsonb(TIME '09:30:45'), to_jsonb(TIMESTAMP '2026-01-15 09:30:45');
SELECT to_jsonb(TIMESTAMPTZ '2026-01-15 09:30:45+00');
SET TIME ZONE 'America/New_York';
SELECT to_jsonb(TIMESTAMPTZ '2026-01-15 09:30:45+00');
SET TIME ZONE 'UTC';
SELECT to_jsonb(INTERVAL '1 day 02:03:04');
SELECT to_jsonb(UUID '550e8400-e29b-41d4-a716-446655440000');
SELECT to_jsonb(ARRAY[1, NULL, 3]);
SELECT to_jsonb('{{1,2},{3,4}}'::int[]);
SELECT to_jsonb(NULL::int), to_json(NULL::text);
SELECT to_json('abc'::text), to_json(ARRAY['a','b']);

-- =============================================================================
-- 7. Table-backed tests: whole-row to_jsonb/row_to_json, aggregates, SRFs
-- =============================================================================
DROP TABLE IF EXISTS pg_jsonb_items;
CREATE TABLE pg_jsonb_items (
    id BIGINT PRIMARY KEY,
    grp TEXT,
    k TEXT,
    val INT,
    doc JSONB
);

INSERT INTO pg_jsonb_items VALUES
    (1, 'g1', 'a', 10, '{"tags":["x","y"],"meta":{"score":10,"ok":true}}'),
    (2, 'g1', 'b', 20, '{"tags":["y","z"],"meta":{"score":20,"ok":false}}'),
    (3, 'g1', 'a', 30, '{"tags":[],"meta":{"score":null}}'),
    (4, 'g2', 'k1', NULL, '{"tags":["solo"],"meta":{"score":5}}'),
    (5, 'g2', 'k2', 40, NULL);

-- Whole-row to_jsonb(t), to_json(t), row_to_json(t)
SELECT id, to_jsonb(t) AS j FROM pg_jsonb_items t ORDER BY id;
SELECT id, row_to_json(t) AS j FROM pg_jsonb_items t ORDER BY id;
SELECT id, to_json(pg_jsonb_items) AS j FROM pg_jsonb_items ORDER BY id;

-- Table-backed operators (row + column storage)
SELECT id FROM pg_jsonb_items WHERE doc @> '{"meta":{"ok":true}}'::jsonb ORDER BY id;
SELECT id FROM pg_jsonb_items WHERE doc -> 'tags' ? 'y' ORDER BY id;
SELECT id FROM pg_jsonb_items WHERE doc -> 'tags' ?| ARRAY['solo','x'] ORDER BY id;
SELECT id FROM pg_jsonb_items WHERE doc -> 'tags' ?& ARRAY['x','y'] ORDER BY id;
SELECT id, doc #>> '{meta,score}' AS score FROM pg_jsonb_items ORDER BY id;
SELECT id, doc #- '{meta,ok}' AS stripped FROM pg_jsonb_items ORDER BY id;
SELECT id, jsonb_set(doc, '{meta,score}', '100'::jsonb) AS updated FROM pg_jsonb_items ORDER BY id;

-- Aggregates: jsonb_agg, json_agg, DISTINCT, ORDER BY, FILTER
SELECT jsonb_agg(val ORDER BY id) FROM pg_jsonb_items;
SELECT json_agg(val ORDER BY id DESC) FROM pg_jsonb_items;
SELECT jsonb_agg(DISTINCT k ORDER BY k) FROM pg_jsonb_items;
SELECT grp, jsonb_agg(val ORDER BY id) AS vals FROM pg_jsonb_items GROUP BY grp ORDER BY grp;
SELECT grp, jsonb_agg(val ORDER BY id) FILTER (WHERE val IS NOT NULL) AS non_null_vals
  FROM pg_jsonb_items GROUP BY grp ORDER BY grp;
SELECT jsonb_agg(val) FROM pg_jsonb_items WHERE id < 0;

-- Aggregates: jsonb_object_agg, json_object_agg, ORDER BY, FILTER, duplicate keys last-wins
SELECT grp, jsonb_object_agg(k, val ORDER BY id) AS obj
  FROM pg_jsonb_items GROUP BY grp ORDER BY grp;
SELECT grp, json_object_agg(k, val ORDER BY id DESC) AS obj
  FROM pg_jsonb_items GROUP BY grp ORDER BY grp;
SELECT grp, jsonb_object_agg(k, val ORDER BY id) FILTER (WHERE val IS NOT NULL) AS obj
  FROM pg_jsonb_items GROUP BY grp ORDER BY grp;
SELECT jsonb_object_agg(k, val) FROM pg_jsonb_items WHERE id < 0;
-- NULL key in jsonb_object_agg must fail with 22004
-- @sqlstate
SELECT jsonb_object_agg(CASE WHEN id = 1 THEN NULL ELSE k END, val) FROM pg_jsonb_items;

-- =============================================================================
-- 8. Set-returning functions (FROM + WITH ORDINALITY + target-list)
-- =============================================================================
SELECT * FROM jsonb_array_elements('[1, "two", true, null, {"k":3}]'::jsonb);
SELECT * FROM jsonb_array_elements_text('[1, "two", true, null]'::jsonb);
SELECT value::jsonb FROM jsonb_array_elements_text('[{"k":3}]'::jsonb);
SELECT value, ord FROM jsonb_array_elements('["a","b","c"]'::jsonb) WITH ORDINALITY AS t(value, ord);
SELECT t.value, t.ordinality FROM jsonb_array_elements_text('["a","b"]'::jsonb) WITH ORDINALITY AS t;
SELECT * FROM jsonb_array_elements('[]'::jsonb);
SELECT * FROM jsonb_array_elements(NULL::jsonb);
SELECT * FROM json_array_elements('[10,20]'::json);
SELECT * FROM json_array_elements_text('[10,20]'::json);

SELECT k FROM jsonb_object_keys('{"b":2,"a":1,"c":null}'::jsonb) AS k ORDER BY k;
SELECT k, o FROM jsonb_object_keys('{"a":1,"b":2}'::jsonb) WITH ORDINALITY AS t(k, o) ORDER BY k;
SELECT * FROM jsonb_object_keys('{}'::jsonb);
SELECT * FROM jsonb_object_keys(NULL::jsonb);
SELECT k FROM json_object_keys('{"z":1,"a":2}'::json) AS k ORDER BY k;

SELECT key, value FROM jsonb_each('{"b":2,"a":"hi","c":null,"d":[1,2]}'::jsonb) ORDER BY key;
SELECT key, value FROM jsonb_each_text('{"b":2,"a":"hi","c":null}'::jsonb) ORDER BY key;
SELECT key, value::jsonb FROM jsonb_each_text('{"d":[1,2]}'::jsonb) ORDER BY key;
SELECT t.key, t.value FROM jsonb_each('{"a":1,"b":2}'::jsonb) AS t ORDER BY t.key;
SELECT x, y, n FROM jsonb_each_text('{"a":1,"b":2}'::jsonb) WITH ORDINALITY AS t(x, y, n) ORDER BY x;
SELECT * FROM jsonb_each('{}'::jsonb);
SELECT * FROM jsonb_each(NULL::jsonb);
SELECT key, value FROM json_each('{"x":10}'::json) ORDER BY key;
SELECT key, value FROM json_each_text('{"x":10}'::json) ORDER BY key;

-- Target-list SRFs
SELECT jsonb_array_elements('[10, 20, 30]'::jsonb) AS elem;
SELECT jsonb_array_elements_text('["a", "b"]'::jsonb) AS elem;
SELECT jsonb_object_keys('{"a":1,"b":2}'::jsonb) AS k ORDER BY k;

-- Error cases on wrong container type for SRFs
-- @sqlstate
SELECT * FROM jsonb_array_elements('{"a":1}'::jsonb);
-- @sqlstate
SELECT * FROM jsonb_object_keys('[1,2]'::jsonb);
-- @sqlstate
SELECT * FROM jsonb_each('[1,2]'::jsonb);

-- ANALYZE table / column / in-transaction / error cases
ANALYZE pg_jsonb_items;
ANALYZE pg_jsonb_items (doc);
ANALYZE VERBOSE pg_jsonb_items;
BEGIN;
ANALYZE pg_jsonb_items;
COMMIT;
-- @sqlstate
ANALYZE pg_jsonb_items (no_such_col);

DROP TABLE pg_jsonb_items;
