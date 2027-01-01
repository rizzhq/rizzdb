-- Native SQL ARRAY types, constructors, subscripting, array scalar functions,
-- ordered-set array_agg/string_agg, bool_and/every/bool_or, and unnest/generate_subscripts SRFs.

-- Table with 1D and 2D array columns
DROP TABLE IF EXISTS pg_arr_tbl;
CREATE TABLE pg_arr_tbl (
    id INTEGER PRIMARY KEY,
    grp TEXT,
    nums INTEGER[],
    tags TEXT[],
    grid TEXT[][],
    flag BOOLEAN
);

INSERT INTO pg_arr_tbl VALUES
    (1, 'a', ARRAY[10, 20, 30], ARRAY['alpha', 'beta'], ARRAY[ARRAY['r1c1', 'r1c2'], ARRAY['r2c1', 'r2c2']], true),
    (2, 'a', ARRAY[40, NULL, 60], ARRAY['gamma', 'a,b', 'c"d'], ARRAY[ARRAY['x', 'y']], true),
    (3, 'b', '{}'::integer[], ARRAY[]::text[], NULL, false),
    (4, 'b', NULL, ARRAY['solo'], ARRAY[ARRAY['only']], true),
    (5, 'c', ARRAY[1, 2], NULL, NULL, NULL);

SELECT id, nums, tags, grid FROM pg_arr_tbl ORDER BY id;

-- Subscripting (1-based, out-of-bounds -> NULL, NULL array -> NULL)
SELECT id, nums[1] AS first_n, nums[2] AS second_n, nums[99] AS oob, nums[0] AS zero_idx, tags[2] AS second_t
  FROM pg_arr_tbl ORDER BY id;

-- Array dimensions & scalar functions
SELECT
    id,
    array_length(nums, 1) AS len1,
    array_lower(nums, 1) AS lb1,
    array_upper(nums, 1) AS ub1,
    array_ndims(nums) AS nd,
    cardinality(nums) AS card,
    array_ndims(grid) AS grid_nd,
    array_length(grid, 1) AS grid_l1,
    array_length(grid, 2) AS grid_l2,
    cardinality(grid) AS grid_card
  FROM pg_arr_tbl ORDER BY id;

-- array_to_string & string_to_array
SELECT id, array_to_string(nums, '-', 'NA') AS s1, array_to_string(tags, '|') AS s2
  FROM pg_arr_tbl ORDER BY id;
SELECT string_to_array('a,b,NULL,d', ',', 'NULL');
SELECT string_to_array('x--y--z', '--');
SELECT string_to_array('', ',');

-- array_append, array_prepend, array_cat, array_position
SELECT
    array_append(ARRAY[1, 2], 3) AS app,
    array_prepend(0, ARRAY[1, 2]) AS prep,
    array_cat(ARRAY[1, 2], ARRAY[3, 4]) AS cat,
    array_position(ARRAY['a', 'b', 'c', 'b'], 'b') AS pos1,
    array_position(ARRAY['a', 'b', 'c', 'b'], 'b', 3) AS pos2,
    array_position(ARRAY['a', 'b'], 'z') AS pos_miss;

-- ARRAY(SELECT ...) typed subquery
SELECT ARRAY(SELECT id FROM pg_arr_tbl ORDER BY id) AS all_ids;
SELECT ARRAY(SELECT id FROM pg_arr_tbl WHERE id < 0) AS empty_ids;
SELECT pg_typeof(ARRAY(SELECT id FROM pg_arr_tbl ORDER BY id));

-- array_agg(... ORDER BY ...), DISTINCT, FILTER, NULL preservation, empty -> NULL
SELECT
    grp,
    array_agg(id ORDER BY id DESC) AS ids_desc,
    array_agg(flag ORDER BY id) AS flags,
    bool_and(flag) AS all_true,
    every(flag) AS every_true,
    bool_or(flag) AS any_true,
    string_agg(COALESCE(tags[1], 'none'), ',' ORDER BY id DESC) AS first_tags
  FROM pg_arr_tbl
  GROUP BY grp
  ORDER BY grp;

SELECT
    array_agg(DISTINCT grp ORDER BY grp DESC) AS distinct_grps,
    string_agg(DISTINCT grp, ';' ORDER BY grp ASC) AS distinct_str,
    array_agg(id ORDER BY id) FILTER (WHERE flag IS TRUE) AS true_ids
  FROM pg_arr_tbl;

SELECT array_agg(id), bool_and(flag), bool_or(flag), string_agg(grp, ',')
  FROM pg_arr_tbl WHERE id < 0;

-- unnest and generate_subscripts in SELECT target list (lockstep zip)
SELECT id, unnest(nums) AS n, generate_subscripts(nums, 1) AS sub
  FROM pg_arr_tbl
  WHERE id <= 3
  ORDER BY id, sub;

SELECT unnest(ARRAY[10, 20]), unnest(ARRAY['a', 'b', 'c']);
SELECT unnest(ARRAY[ARRAY[1, 2], ARRAY[3, 4]]);
SELECT generate_subscripts(ARRAY[10, 20, 30], 1, true);

-- unnest and generate_subscripts in FROM clause (with and without ORDINALITY)
SELECT x, ord FROM unnest(ARRAY['p', 'q', 'r']) WITH ORDINALITY AS u(x, ord) ORDER BY ord;
SELECT s FROM generate_subscripts(ARRAY[100, 200, 300], 1) AS g(s) ORDER BY s;

-- High-scale NUMERIC[] preserves >6 fractional digits without scale-6 truncation
SELECT '{0.12345678901234567890,-99999999999999999999.123456789012,NULL}'::numeric[];
SELECT ('{0.12345678901234567890,1.5}'::numeric[])[1]::text;

-- Typed ARRAY_POSITION: TIMESTAMPTZ[], mixed-scale NUMERIC[], cross-numeric, extreme bounds
SELECT array_position(ARRAY['2025-06-15 10:00:00+00'::timestamptz, '2025-06-16 00:00:00+00'::timestamptz], '2025-06-15 12:00:00+02'::timestamptz);
SELECT array_position(ARRAY[1.0, 2.50]::numeric[], 1.00::numeric);
SELECT array_position(ARRAY[1.0, 2.50]::numeric[], 2.5);
SELECT array_position(ARRAY[10, 20, 30], 10, 2147483647);
SELECT array_position(ARRAY[10, 20, 30], 10, -2147483648);
SELECT array_position('[-5:-4]={10,20}'::int4[], 20, 2147483647);

-- Nested array subscripts preserve element type across chained indexing
SELECT (ARRAY[ARRAY[10, 20], ARRAY[30, 40]])[1][2] > 15, ('{{10,20},{30,40}}'::int4[])[2][1] + 5;

DROP TABLE pg_arr_tbl;
