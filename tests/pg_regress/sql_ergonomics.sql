-- PostgreSQL SQL ergonomics: JOIN USING, (VALUES ...) subqueries,
-- leading/trailing dot numeric literals, and 3-part schema.table.col validation.

-- =============================================================================
-- 1. Leading and trailing dot numeric literals (.5, 1., .5e2, 1.e-2)
-- =============================================================================

SELECT .5, 1., .25 + 1., 1. + .5, -.5, -1.;
SELECT .5e2, 1.e2, 1.e-2, .5e+1, 2.5e0;
SELECT pg_typeof(.5), pg_typeof(1.), pg_typeof(.5e2), pg_typeof(1.e-2);
SELECT .5 = 0.5, 1. = 1, 1. = 1.0, .5e2 = 50, 1.e-2 = 0.01;
SELECT 1.00 = 1.;
-- Trailing identifier junk must fail
SELECT 1.abc;
SELECT .5abc;

-- =============================================================================
-- 2. (VALUES ...) subqueries in scalar, IN, NOT IN, ANY, ALL, EXISTS, ARRAY
-- =============================================================================

SELECT (VALUES (42)) AS v;
SELECT (VALUES ('hello')) AS v;
SELECT (VALUES (1 + 2)) + 10 AS v;
-- Multi-row scalar VALUES subquery must error (21000)
SELECT (VALUES (1), (2));

SELECT 2 IN (VALUES (1), (2), (3)) AS in_hit,
       9 IN (VALUES (1), (2), (3)) AS in_miss,
       2 NOT IN (VALUES (1), (3)) AS not_in_hit,
       2 NOT IN (VALUES (1), (2)) AS not_in_miss,
       2 NOT IN (VALUES (1), (NULL)) AS not_in_null;

SELECT 2 = ANY (VALUES (1), (2), (3)) AS eq_any_hit,
       9 = ANY (VALUES (1), (2), (3)) AS eq_any_miss,
       2 <> ALL (VALUES (1), (3)) AS ne_all_hit,
       2 <> ALL (VALUES (1), (2)) AS ne_all_miss;

SELECT EXISTS (VALUES (1)) AS ex_true,
       EXISTS (SELECT 1 FROM (VALUES (1)) AS t(x) WHERE x > 5) AS ex_false;

SELECT ARRAY(VALUES (10), (20), (30)) AS arr_vals;

CREATE TABLE erg_nums (id INT PRIMARY KEY, v INT);
INSERT INTO erg_nums VALUES (1, 10), (2, 20), (3, 30), (4, 40);

SELECT id, v FROM erg_nums
 WHERE v IN (VALUES (10), (30))
 ORDER BY id;

SELECT id, v FROM erg_nums
 WHERE v NOT IN (VALUES (10), (30))
 ORDER BY id;

SELECT id, v FROM erg_nums
 WHERE v = ANY (VALUES (20), (40))
 ORDER BY id;

SELECT id, v FROM erg_nums
 WHERE v <> ALL (VALUES (20), (40))
 ORDER BY id;

SELECT id, (VALUES (v * 2)) AS doubled
  FROM erg_nums
 ORDER BY id;

-- =============================================================================
-- 3. JOIN ... USING (col, ...)
-- =============================================================================

CREATE TABLE erg_a (k1 INT, k2 TEXT, a_only INT, shared INT);
CREATE TABLE erg_b (b_only TEXT, k2 TEXT, k1 INT, shared INT);
CREATE TABLE erg_c (k1 INT, c_only INT);

INSERT INTO erg_a VALUES
  (1, 'x', 100, 10),
  (2, 'y', 200, 20),
  (3, 'z', 300, 30);

INSERT INTO erg_b VALUES
  ('b1', 'x', 1, 11),
  ('b2', 'y', 2, 22),
  ('b4', 'w', 4, 44);

INSERT INTO erg_c VALUES
  (1, 1000),
  (4, 4000),
  (5, 5000);

-- INNER JOIN USING single column: USING column first, then left, then right
SELECT * FROM erg_a JOIN erg_b USING (k1) ORDER BY k1;

-- INNER JOIN USING multiple columns in non-table order: exact USING list order!
SELECT * FROM erg_a JOIN erg_b USING (k2, k1) ORDER BY k1;

-- Qualified references still access both sides; unqualified reads merged column
SELECT k1, erg_a.k1 AS ak1, erg_b.k1 AS bk1, erg_a.shared AS ash, erg_b.shared AS bsh
  FROM erg_a JOIN erg_b USING (k1)
 ORDER BY k1;

-- LEFT JOIN USING
SELECT * FROM erg_a LEFT JOIN erg_b USING (k1, k2) ORDER BY k1;
SELECT k1, erg_a.k1 AS ak1, erg_b.k1 AS bk1, a_only, b_only
  FROM erg_a LEFT JOIN erg_b USING (k1, k2)
 ORDER BY k1;

-- RIGHT JOIN USING: unqualified and * expose right-side column
SELECT * FROM erg_a RIGHT JOIN erg_b USING (k1, k2) ORDER BY k1;
SELECT k1, erg_a.k1 AS ak1, erg_b.k1 AS bk1, a_only, b_only
  FROM erg_a RIGHT JOIN erg_b USING (k1, k2)
 ORDER BY k1;

-- FULL JOIN USING: unqualified and * coalesce left and right
SELECT * FROM erg_a FULL JOIN erg_b USING (k1, k2) ORDER BY k1;
SELECT k1, k2, erg_a.k1 AS ak1, erg_b.k1 AS bk1, a_only, b_only
  FROM erg_a FULL JOIN erg_b USING (k1, k2)
 ORDER BY k1;

-- Chained FULL JOIN USING followed by INNER/LEFT JOIN USING on coalesced key
SELECT k1, a_only, b_only, c_only
  FROM erg_a FULL JOIN erg_b USING (k1)
       JOIN erg_c USING (k1)
 ORDER BY k1;

SELECT *
  FROM erg_a FULL JOIN erg_b USING (k1, k2)
       LEFT JOIN erg_c USING (k1)
 ORDER BY k1;

-- JOIN USING with GROUP BY / aggregate
SELECT k1, COUNT(*) AS cnt, SUM(a_only) AS s
  FROM erg_a JOIN erg_b USING (k1)
 GROUP BY k1
 ORDER BY k1;

-- JOIN USING with derived tables / VALUES
SELECT *
  FROM (VALUES (1, 'a'), (2, 'b')) AS l(id, lv)
  JOIN (VALUES (2, 'B'), (3, 'C')) AS r(id, rv) USING (id)
 ORDER BY id;

-- JOIN USING with type coercion (INT vs BIGINT)
CREATE TABLE erg_i4 (id INT, x TEXT);
CREATE TABLE erg_i8 (id BIGINT, y TEXT);
INSERT INTO erg_i4 VALUES (1, 'one'), (2, 'two');
INSERT INTO erg_i8 VALUES (2, 'TWO'), (3, 'THREE');
SELECT * FROM erg_i4 FULL JOIN erg_i8 USING (id) ORDER BY id;

-- JOIN USING error cases (SQLSTATE parity)
SELECT * FROM erg_a JOIN erg_b USING (k1, k1);
SELECT * FROM erg_a JOIN erg_b USING (no_such_col);
SELECT * FROM erg_a JOIN erg_b USING (a_only);
SELECT * FROM erg_a JOIN erg_b USING (b_only);
SELECT * FROM erg_a NATURAL JOIN erg_b USING (k1);
SELECT * FROM erg_a CROSS JOIN erg_b USING (k1);
SELECT * FROM erg_a JOIN erg_b USING ();

CREATE TABLE erg_str_id (k1 TEXT, z INT);
SELECT * FROM erg_a JOIN erg_str_id USING (k1);

-- Ambiguous column on left side before USING
SELECT * FROM erg_a CROSS JOIN erg_b JOIN erg_c USING (k1);

-- =============================================================================
-- 4. 3-part schema.table.col validation
-- =============================================================================

CREATE SCHEMA erg_s1;
CREATE SCHEMA erg_s2;

CREATE TABLE public.erg_t (id INT PRIMARY KEY, val TEXT);
CREATE TABLE erg_s1.erg_t (id INT PRIMARY KEY, val TEXT);
CREATE TABLE erg_s2.erg_u (id INT PRIMARY KEY, val TEXT);

INSERT INTO public.erg_t VALUES (1, 'pub');
INSERT INTO erg_s1.erg_t VALUES (2, 's1');
INSERT INTO erg_s2.erg_u VALUES (3, 's2');

-- Valid 3-part references on unaliased tables (explicit and implicit schema)
SELECT public.erg_t.id, public.erg_t.val FROM public.erg_t ORDER BY public.erg_t.id;
SELECT public.erg_t.id, public.erg_t.val FROM erg_t ORDER BY public.erg_t.id;
SELECT erg_s1.erg_t.id, erg_s1.erg_t.val FROM erg_s1.erg_t ORDER BY erg_s1.erg_t.id;
SELECT erg_s1.erg_t.id, erg_s2.erg_u.val
  FROM erg_s1.erg_t JOIN erg_s2.erg_u ON erg_s1.erg_t.id < erg_s2.erg_u.id
 ORDER BY erg_s1.erg_t.id;

-- Valid 3-part reference in UPDATE / DELETE
UPDATE erg_s1.erg_t SET val = 's1_upd' WHERE erg_s1.erg_t.id = 2;
SELECT erg_s1.erg_t.id, erg_s1.erg_t.val FROM erg_s1.erg_t;

-- Valid 3-part reference on an unaliased view
CREATE VIEW erg_s1.erg_v AS SELECT id, val FROM erg_s1.erg_t;
SELECT erg_s1.erg_v.id, erg_s1.erg_v.val FROM erg_s1.erg_v;

-- Invalid 3-part references: wrong schema must fail with 42P01
SELECT bogus_schema.erg_t.id FROM public.erg_t;
SELECT erg_s2.erg_t.id FROM erg_s1.erg_t;
SELECT public.erg_t.id FROM erg_s1.erg_t;
SELECT bogus_schema.erg_v.id FROM erg_s1.erg_v;

-- Invalid 3-part references: aliased table hides schema.table.col (42P01)
SELECT public.erg_t.id FROM public.erg_t AS a;
SELECT public.a.id FROM public.erg_t AS a;
SELECT erg_s1.erg_t.id FROM erg_s1.erg_t AS t1;

-- Valid schema.table with nonexistent column must fail with 42703
SELECT public.erg_t.no_such_col FROM public.erg_t;
SELECT erg_s1.erg_t.no_such_col FROM erg_s1.erg_t;

-- Cleanup
DROP VIEW erg_s1.erg_v;
DROP TABLE erg_s2.erg_u;
DROP TABLE erg_s1.erg_t;
DROP TABLE public.erg_t;
DROP SCHEMA erg_s2;
DROP SCHEMA erg_s1;
DROP TABLE erg_str_id;
DROP TABLE erg_i8;
DROP TABLE erg_i4;
DROP TABLE erg_c;
DROP TABLE erg_b;
DROP TABLE erg_a;
DROP TABLE erg_nums;
