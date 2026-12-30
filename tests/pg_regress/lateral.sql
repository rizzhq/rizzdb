-- LATERAL derived tables, implicit and explicit correlated FROM SRFs, and WITH ORDINALITY.
-- Covers INNER/CROSS/LEFT JOIN LATERAL, VALUES/UNION in LATERAL, ON predicates, multi-level
-- and nested lateral chains, uncorrelated LATERAL under RIGHT/FULL JOIN, JOIN USING,
-- all supported table functions (unnest, generate_series, generate_subscripts,
-- jsonb_array_elements*, jsonb_each*, jsonb_object_keys, regexp_matches), and PG 19 error parity.

DROP TABLE IF EXISTS pg_lat_items;
DROP TABLE IF EXISTS pg_lat_orders;
DROP TABLE IF EXISTS pg_lat_docs;

CREATE TABLE pg_lat_orders (
    id INTEGER PRIMARY KEY,
    customer TEXT NOT NULL,
    n INTEGER,
    tags TEXT[],
    nums INTEGER[]
);

CREATE TABLE pg_lat_items (
    id INTEGER PRIMARY KEY,
    order_id INTEGER NOT NULL,
    sku TEXT NOT NULL,
    price INTEGER NOT NULL
);

CREATE TABLE pg_lat_docs (
    id INTEGER PRIMARY KEY,
    payload JSONB,
    arr JSONB,
    txt TEXT
);

INSERT INTO pg_lat_orders VALUES
    (1, 'alice', 3, ARRAY['urgent', 'vip'], ARRAY[10, 20, 30]),
    (2, 'bob',   2, ARRAY['std'],           ARRAY[40, NULL]),
    (3, 'carol', 0, '{}'::text[],           '{}'::integer[]),
    (4, 'dave',  NULL, NULL,                NULL);

INSERT INTO pg_lat_items VALUES
    (101, 1, 'a1', 50),
    (102, 1, 'a2', 20),
    (103, 1, 'a3', 90),
    (201, 2, 'b1', 15),
    (202, 2, 'b2', 35),
    (999, 9, 'orphan', 100);

INSERT INTO pg_lat_docs VALUES
    (1, '{"a": 1, "b": "two"}'::jsonb, '[10, "hi", true]'::jsonb, 'k1=v1,k2=v2'),
    (2, '{}'::jsonb,                   '[]'::jsonb,               'no_match'),
    (3, NULL,                          NULL,                      NULL),
    (4, '{"x": null}'::jsonb,          '[null, 42]'::jsonb,       'a=1;b=2');

-- 1. Basic LATERAL (SELECT ...) with comma join, CROSS JOIN, INNER JOIN, LEFT JOIN
SELECT o.id, o.customer, s.doubled
  FROM pg_lat_orders o, LATERAL (SELECT o.id * 2 AS doubled) s
  ORDER BY o.id;

SELECT o.id, o.customer, top_i.sku, top_i.price
  FROM pg_lat_orders o
  CROSS JOIN LATERAL (
      SELECT i.sku, i.price
        FROM pg_lat_items i
       WHERE i.order_id = o.id
       ORDER BY i.price DESC
       LIMIT 2
  ) top_i
  ORDER BY o.id, top_i.price DESC;

-- Empty inner results: INNER drops unmatched rows, LEFT preserves with NULLs
SELECT o.id, o.customer, top_i.sku, top_i.price
  FROM pg_lat_orders o
  LEFT JOIN LATERAL (
      SELECT i.sku, i.price
        FROM pg_lat_items i
       WHERE i.order_id = o.id
       ORDER BY i.price DESC
       LIMIT 1
  ) top_i ON true
  ORDER BY o.id;

-- LATERAL with LIMIT + OFFSET and aggregates inside lateral subquery
SELECT o.id, s.cnt, s.total
  FROM pg_lat_orders o
  LEFT JOIN LATERAL (
      SELECT COUNT(*) AS cnt, SUM(i.price) AS total
        FROM pg_lat_items i
       WHERE i.order_id = o.id
  ) s ON true
  ORDER BY o.id;

SELECT o.id, s.sku
  FROM pg_lat_orders o
  LEFT JOIN LATERAL (
      SELECT i.sku
        FROM pg_lat_items i
       WHERE i.order_id = o.id
       ORDER BY i.id ASC
       LIMIT 1 OFFSET 1
  ) s ON true
  ORDER BY o.id;

-- 2. LATERAL (VALUES ...) and LATERAL (SELECT ... UNION [ALL] ...)
SELECT o.id, v.label, v.val
  FROM pg_lat_orders o
  CROSS JOIN LATERAL (
      VALUES ('id', o.id), ('n', o.n)
  ) AS v(label, val)
  ORDER BY o.id, v.label;

SELECT o.id, u.v
  FROM pg_lat_orders o
  CROSS JOIN LATERAL (
      SELECT o.id AS v
      UNION ALL
      SELECT o.id + 100 AS v
  ) u
  ORDER BY o.id, u.v;

-- 3. ON predicates on INNER and LEFT JOIN LATERAL (including false ON & correlated subquery in ON)
SELECT o.id, i.sku, i.price
  FROM pg_lat_orders o
  INNER JOIN LATERAL (
      SELECT sku, price FROM pg_lat_items WHERE order_id = o.id
  ) i ON i.price >= 35
  ORDER BY o.id, i.sku;

SELECT o.id, i.sku, i.price
  FROM pg_lat_orders o
  LEFT JOIN LATERAL (
      SELECT sku, price FROM pg_lat_items WHERE order_id = o.id
  ) i ON i.price >= 40
  ORDER BY o.id, i.sku;

SELECT o.id, i.sku
  FROM pg_lat_orders o
  LEFT JOIN LATERAL (
      SELECT sku, price FROM pg_lat_items WHERE order_id = o.id
  ) i ON false
  ORDER BY o.id;

SELECT o.id, i.sku
  FROM pg_lat_orders o
  LEFT JOIN LATERAL (
      SELECT sku, price FROM pg_lat_items WHERE order_id = o.id
  ) i ON EXISTS (SELECT 1 FROM pg_lat_items x WHERE x.order_id = o.id AND x.price > i.price)
  ORDER BY o.id, i.sku;

-- 4. Implicit and explicit correlated FROM SRFs with WITH ORDINALITY
SELECT o.id, u.tag, u.ord
  FROM pg_lat_orders o, unnest(o.tags) WITH ORDINALITY AS u(tag, ord)
  ORDER BY o.id, u.ord;

SELECT o.id, u.tag, u.ord
  FROM pg_lat_orders o
  LEFT JOIN LATERAL unnest(o.tags) WITH ORDINALITY AS u(tag, ord) ON true
  ORDER BY o.id, u.ord;

-- Default column names & partial column alias with WITH ORDINALITY
SELECT o.id, unnest, ordinality
  FROM pg_lat_orders o, unnest(o.nums) WITH ORDINALITY
  ORDER BY o.id, ordinality;

SELECT o.id, u, ordinality
  FROM pg_lat_orders o, unnest(o.nums) WITH ORDINALITY AS u
  ORDER BY o.id, ordinality;

SELECT o.id, u.elem, u.ordinality
  FROM pg_lat_orders o, unnest(o.nums) WITH ORDINALITY AS u(elem)
  ORDER BY o.id, u.ordinality;

-- generate_series (int, decimal) & generate_subscripts correlated
SELECT o.id, g.x, g.ord
  FROM pg_lat_orders o
  LEFT JOIN generate_series(1, o.n) WITH ORDINALITY AS g(x, ord) ON true
  ORDER BY o.id, g.ord;

SELECT o.id, s.idx, o.nums[s.idx] AS elem
  FROM pg_lat_orders o, generate_subscripts(o.nums, 1) AS s(idx)
  ORDER BY o.id, s.idx;

-- Correlated SRF whose argument itself contains a correlated subquery
SELECT o.id, g.x
  FROM pg_lat_orders o
  LEFT JOIN generate_series(
      1,
      (SELECT COUNT(*)::integer FROM pg_lat_items i WHERE i.order_id = o.id)
  ) AS g(x) ON true
  ORDER BY o.id, g.x;

-- 5. JSONB SRFs and regexp_matches correlated with WITH ORDINALITY
SELECT d.id, e.value, e.ordinality
  FROM pg_lat_docs d
  LEFT JOIN jsonb_array_elements(d.arr) WITH ORDINALITY AS e ON true
  ORDER BY d.id, e.ordinality;

SELECT d.id, e.val, e.pos
  FROM pg_lat_docs d
  LEFT JOIN jsonb_array_elements_text(d.arr) WITH ORDINALITY AS e(val, pos) ON true
  ORDER BY d.id, e.pos;

SELECT d.id, e.key, e.value, e.ordinality
  FROM pg_lat_docs d
  LEFT JOIN jsonb_each(d.payload) WITH ORDINALITY AS e ON true
  ORDER BY d.id, e.key;

SELECT d.id, e.k, e.v, e.ord
  FROM pg_lat_docs d
  LEFT JOIN LATERAL jsonb_each_text(d.payload) WITH ORDINALITY AS e(k, v, ord) ON true
  ORDER BY d.id, e.k;

SELECT d.id, k.kname
  FROM pg_lat_docs d, jsonb_object_keys(d.payload) AS k(kname)
  ORDER BY d.id, k.kname;

SELECT d.id, m.caps, m.ord
  FROM pg_lat_docs d
  LEFT JOIN regexp_matches(d.txt, '([a-z0-9]+)=([a-z0-9]+)', 'g') WITH ORDINALITY AS m(caps, ord) ON true
  ORDER BY d.id, m.ord;

-- 6. Multi-level lateral chains (o -> s1 -> s2) and nested LATERAL inside LATERAL
SELECT o.id, s1.x, s2.y
  FROM pg_lat_orders o
  CROSS JOIN LATERAL (SELECT o.id * 10 AS x) s1
  CROSS JOIN LATERAL (SELECT s1.x + o.id AS y) s2
  ORDER BY o.id;

SELECT o.id, s1.tag, s2.step
  FROM pg_lat_orders o
  CROSS JOIN LATERAL (
      SELECT u.tag, u.ord
        FROM unnest(o.tags) WITH ORDINALITY AS u(tag, ord)
  ) s1
  CROSS JOIN LATERAL (
      SELECT g AS step FROM generate_series(1, s1.ord::integer) g
  ) s2
  ORDER BY o.id, s1.tag, s2.step;

-- Nested LATERAL inside LATERAL referencing both immediate and grandparent left siblings
SELECT o.id, outer_l.sku, outer_l.boosted
  FROM pg_lat_orders o
  CROSS JOIN LATERAL (
      SELECT i.sku, inner_l.boosted
        FROM pg_lat_items i
        CROSS JOIN LATERAL (SELECT i.price + o.id * 1000 AS boosted) inner_l
       WHERE i.order_id = o.id
  ) outer_l
  ORDER BY o.id, outer_l.sku;

-- Materialized CTE referenced inside LATERAL subquery
WITH item_totals AS MATERIALIZED (
    SELECT order_id, SUM(price) AS tot FROM pg_lat_items GROUP BY order_id
)
SELECT o.id, s.tot
  FROM pg_lat_orders o
  LEFT JOIN LATERAL (
      SELECT t.tot FROM item_totals t WHERE t.order_id = o.id
  ) s ON true
  ORDER BY o.id;

-- 7. Uncorrelated LATERAL stays valid under RIGHT JOIN and FULL JOIN
SELECT o.id, s.v
  FROM pg_lat_orders o
  RIGHT JOIN LATERAL (SELECT 1 AS v UNION ALL SELECT 99 AS v) s ON o.id = s.v
  ORDER BY s.v, o.id;

SELECT o.id, s.v
  FROM pg_lat_orders o
  FULL JOIN LATERAL (SELECT 2 AS v UNION ALL SELECT 50 AS v) s ON o.id = s.v
  ORDER BY o.id NULLS LAST, s.v;

SELECT o.id, g
  FROM pg_lat_orders o
  RIGHT JOIN generate_series(1, 2) g ON o.id = g
  ORDER BY g, o.id;

-- 8. JOIN LATERAL ... USING (...) and trailing JOIN ... USING (...) after LATERAL
SELECT id, o.customer, s.label
  FROM pg_lat_orders o
  JOIN LATERAL (SELECT o.id AS id, o.customer || '_lat' AS label) s USING (id)
  ORDER BY id;

SELECT id, o.customer, s.doubled, d.txt
  FROM pg_lat_orders o
  CROSS JOIN LATERAL (SELECT o.id * 2 AS doubled) s
  LEFT JOIN pg_lat_docs d USING (id)
  ORDER BY id;

-- FULL JOIN ... USING before LATERAL followed by trailing USING / NATURAL joins
DROP TABLE IF EXISTS pg_lat_extra;
CREATE TABLE pg_lat_extra (id INTEGER PRIMARY KEY, tag TEXT NOT NULL);
INSERT INTO pg_lat_docs VALUES (6, NULL, NULL, 'z=9');
INSERT INTO pg_lat_extra VALUES (1, 'ex1'), (2, 'ex2'), (6, 'ex6'), (7, 'ex7');

SELECT id, o.customer, d.txt, s.x, e.tag
  FROM pg_lat_orders o
  FULL JOIN pg_lat_docs d USING (id)
  CROSS JOIN LATERAL (SELECT id * 10 AS x) s
  LEFT JOIN pg_lat_extra e USING (id)
  ORDER BY id;

SELECT id, o.customer, u.v, e.tag
  FROM pg_lat_orders o
  FULL JOIN pg_lat_docs d USING (id)
  LEFT JOIN unnest(o.nums) AS u(v) ON true
  LEFT JOIN pg_lat_extra e USING (id)
  ORDER BY id, u.v NULLS LAST;

SELECT id, o.customer, d.txt, s.x, e.tag
  FROM pg_lat_orders o
  FULL JOIN pg_lat_docs d USING (id)
  CROSS JOIN LATERAL (SELECT id * 10 AS x) s
  FULL JOIN pg_lat_extra e USING (id)
  ORDER BY id;

-- Early-stop LIMIT and EXISTS over large LATERAL derived subquery
SELECT o.id, s.x
  FROM (SELECT id FROM pg_lat_orders WHERE id = 1) o
  CROSS JOIN LATERAL (SELECT g.x FROM generate_series(o.id, o.id + 1500000) AS g(x)) s
  LIMIT 5;

SELECT EXISTS (
    SELECT 1
      FROM pg_lat_orders o
      CROSS JOIN LATERAL (SELECT g FROM generate_series(o.id, o.id + 1500000) g) s
);

-- Valid inner-level aggregates inside LATERAL referencing outer cols in main arg
-- and local cols in FILTER, delimiter arg, or ORDER BY
SELECT o.id, s.cnt
  FROM pg_lat_orders o
  CROSS JOIN LATERAL (
      SELECT COUNT(o.id) FILTER (WHERE i.price > 20) AS cnt
        FROM pg_lat_items i
       WHERE i.order_id = o.id
  ) s
  ORDER BY o.id;

SELECT o.id, s.v
  FROM pg_lat_orders o
  CROSS JOIN LATERAL (
      SELECT STRING_AGG(o.customer, i.sku ORDER BY i.id) AS v
        FROM pg_lat_items i
       WHERE i.order_id = o.id
  ) s
  ORDER BY o.id;

SELECT o.id, s.v
  FROM pg_lat_orders o
  CROSS JOIN LATERAL (
      SELECT ARRAY_AGG(o.id ORDER BY i.price) AS v
        FROM pg_lat_items i
       WHERE i.order_id = o.id
  ) s
  ORDER BY o.id;

-- 9. Negative error parity with PostgreSQL 19
-- RIGHT JOIN LATERAL referencing left side -> 42P10
-- @sqlstate
SELECT * FROM pg_lat_orders o RIGHT JOIN LATERAL (SELECT o.id) s ON true;

-- FULL JOIN LATERAL referencing left side -> 42P10
-- @sqlstate
SELECT * FROM pg_lat_orders o FULL JOIN LATERAL (SELECT o.id) s ON true;

-- Implicit lateral SRF under RIGHT JOIN referencing left side -> 42P10
-- @sqlstate
SELECT * FROM pg_lat_orders o RIGHT JOIN generate_series(1, o.n) g ON true;

-- Non-lateral derived table referencing left sibling (qualified) -> 42P01
-- @sqlstate
SELECT * FROM pg_lat_orders o JOIN (SELECT o.id) s ON true;

-- Non-lateral derived table referencing left sibling (unqualified) -> 42703
-- @sqlstate
SELECT * FROM pg_lat_orders o JOIN (SELECT customer) s ON true;

-- LATERAL before base table -> 42601
-- @sqlstate
SELECT * FROM LATERAL pg_lat_orders;

-- Outer-level aggregate inside LATERAL subquery -> 42803
-- @sqlstate
SELECT o.id, s.v FROM pg_lat_orders o CROSS JOIN LATERAL (SELECT SUM(o.id) AS v FROM pg_lat_items) s;

-- Aggregates inside FROM table-function arguments -> 42803
-- @sqlstate
SELECT o.id, g FROM pg_lat_orders o, generate_series(1, MAX(o.id)) g;

-- @sqlstate
SELECT o.id, u FROM pg_lat_orders o, unnest(ARRAY[SUM(o.id)]) u;

-- @sqlstate
SELECT * FROM generate_series(1, COUNT(*)) g;

-- UPDATE FROM / DELETE USING LATERAL target-table reference -> 42P10 vs non-lateral -> 42P01
-- @sqlstate
UPDATE pg_lat_orders SET n = s.x FROM LATERAL (SELECT pg_lat_orders.id AS x) s;

-- @sqlstate
DELETE FROM pg_lat_orders USING LATERAL (SELECT pg_lat_orders.id AS x) s;

-- @sqlstate
UPDATE pg_lat_orders SET n = s.x FROM (SELECT pg_lat_orders.id AS x) s;

DROP TABLE pg_lat_extra;
DROP TABLE pg_lat_docs;
DROP TABLE pg_lat_items;
DROP TABLE pg_lat_orders;
