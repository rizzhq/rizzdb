-- Scoping rules of the FROM clause's namespace (docs/internals/sql-and-types.md), against PostgreSQL: NATURAL JOIN
-- common columns (unqualified, qualified, `*`, `t.*`), JOIN ON visibility, derived tables with
-- column aliases, sibling and shadowing CTEs, inner-over-outer resolution in correlated scalar,
-- EXISTS and IN subqueries, untyped NULL across UNION branches, and RETURNING wildcards.

-- @skip[non-goal:semi-anti-join-syntax]: LEFT SEMI / LEFT ANTI JOIN (no PostgreSQL syntax; covered by the rizzdb-query scope table test)

DROP TABLE IF EXISTS sc_l;
DROP TABLE IF EXISTS sc_r;
DROP TABLE IF EXISTS sc_s;

CREATE TABLE sc_l (id BIGINT PRIMARY KEY, k BIGINT, a TEXT);
CREATE TABLE sc_r (id BIGINT PRIMARY KEY, k BIGINT, b TEXT);
CREATE TABLE sc_s (id BIGINT PRIMARY KEY, v BIGINT);

INSERT INTO sc_l VALUES (1, 1, 'l1'), (2, 2, 'l2'), (3, 2, 'l3'), (4, NULL, 'l4');
INSERT INTO sc_r VALUES (1, 1, 'r1'), (2, 2, 'r2'), (3, 3, 'r3'), (5, 2, 'r5');
INSERT INTO sc_s VALUES (1, 10), (2, 20);

-- NATURAL JOIN: the common columns once, unqualified names resolve to them
SELECT * FROM sc_l NATURAL JOIN sc_r ORDER BY id;
SELECT id, k, a, b FROM sc_l NATURAL JOIN sc_r WHERE k >= 1 ORDER BY id;
SELECT * FROM sc_l NATURAL LEFT JOIN sc_r ORDER BY id;

-- NATURAL JOIN: a right-hand common column stays reachable qualified, and through t.*
SELECT sc_r.id, sc_r.k, b FROM sc_l NATURAL JOIN sc_r ORDER BY 1;
SELECT sc_r.* FROM sc_l NATURAL JOIN sc_r ORDER BY 1;
SELECT sc_l.*, b FROM sc_l NATURAL JOIN sc_r ORDER BY 1;

-- JOIN ON sees both sides; t.* expands one side
SELECT l.id, r.b FROM sc_l l JOIN sc_r r ON l.k = r.k AND r.b <> 'r5' ORDER BY 1, 2;
SELECT l.*, r.b FROM sc_l l LEFT JOIN sc_r r ON l.id = r.id ORDER BY l.id;
SELECT r.id, l.a FROM sc_r r LEFT JOIN sc_l l ON l.id = r.id WHERE l.id IS NULL ORDER BY 1;

-- Derived tables: column aliases rename, `*` expands the derived columns
SELECT d.x, d.y FROM (SELECT id, k FROM sc_l) AS d(x, y) WHERE d.y >= 2 ORDER BY d.x;
SELECT * FROM (SELECT id AS i, a FROM sc_l WHERE id < 3) d ORDER BY i;
SELECT l.id, d.c FROM sc_l l JOIN (SELECT k, count(*) AS c FROM sc_r GROUP BY k) d ON d.k = l.k ORDER BY l.id;

-- CTEs: a later CTE sees an earlier one; a CTE shadows a table of the same name
WITH c1 AS (SELECT id, k FROM sc_l), c2 AS (SELECT id, k * 10 AS k10 FROM c1) SELECT * FROM c2 ORDER BY id;
WITH sc_r AS (SELECT 100 AS id, 1 AS k, 'cte' AS b) SELECT * FROM sc_r;
WITH c AS (SELECT id, k FROM sc_l) SELECT c1.id, c2.id FROM c c1 JOIN c c2 ON c1.k = c2.k AND c1.id < c2.id ORDER BY 1, 2;

-- Correlated subqueries: an unqualified name resolves in the inner FROM first
SELECT id, (SELECT count(*) FROM sc_r WHERE sc_r.k = sc_l.k) AS c FROM sc_l ORDER BY id;
SELECT id FROM sc_l WHERE EXISTS (SELECT 1 FROM sc_r WHERE sc_r.id = sc_l.id AND b = 'r2') ORDER BY id;
SELECT id FROM sc_l WHERE k IN (SELECT k FROM sc_r WHERE id > 2) ORDER BY id;
SELECT id, (SELECT max(id) FROM sc_r WHERE k = 2) AS m FROM sc_l ORDER BY id;
SELECT COALESCE((SELECT k FROM sc_r WHERE id = 99), 0) AS z;

-- UNION: an untyped NULL branch takes the peer branch's type; wildcards line up
-- @unordered
SELECT id, NULL FROM sc_l WHERE id = 1 UNION ALL SELECT id, a FROM sc_l WHERE id = 2;
-- @unordered
SELECT NULL, NULL UNION ALL SELECT id, k FROM sc_l WHERE id = 1;
-- @unordered
SELECT * FROM sc_l WHERE id = 1 UNION ALL SELECT * FROM sc_r WHERE id = 2;

-- RETURNING: `*`, `t.*` and expressions over the target's columns
INSERT INTO sc_s VALUES (10, 1) RETURNING *;
UPDATE sc_s SET v = v + 1 WHERE id = 10 RETURNING sc_s.*, v * 2 AS dbl;
DELETE FROM sc_s WHERE id = 10 RETURNING id, v;

-- NATURAL JOIN: duplicate right-side common column is rejected (42702) and * lists common columns first
SELECT * FROM sc_l NATURAL JOIN (SELECT 1 AS k, 2 AS k) d;
CREATE TABLE sc_nat_l (x TEXT, k BIGINT, id BIGINT PRIMARY KEY);
CREATE TABLE sc_nat_r (y TEXT, id BIGINT PRIMARY KEY, k BIGINT);
INSERT INTO sc_nat_l VALUES ('lx', 10, 1);
INSERT INTO sc_nat_r VALUES ('ry', 1, 10);
SELECT * FROM sc_nat_l NATURAL JOIN sc_nat_r ORDER BY id;
DROP TABLE sc_nat_l;
DROP TABLE sc_nat_r;

-- Duplicate FROM table names / aliases are rejected (42712)
SELECT * FROM sc_l, sc_l;
SELECT * FROM sc_l a, sc_r a;

-- Correlated subqueries in INNER JOIN ON and LEFT JOIN ON see both joined tables
SELECT l.id, r.id FROM sc_l l INNER JOIN sc_r r
  ON l.k = r.k AND EXISTS (SELECT 1 FROM sc_s s WHERE s.id = l.id AND s.v = r.k * 10)
  ORDER BY l.id, r.id;
SELECT l.id, r.id FROM sc_l l LEFT JOIN sc_r r
  ON l.k = r.k AND EXISTS (SELECT 1 FROM sc_s s WHERE s.id = l.id AND s.v = r.k * 10)
  ORDER BY l.id, r.id;
SELECT l.id, r.b FROM sc_l l LEFT JOIN sc_r r
  ON r.k = (SELECT max(s.id) FROM sc_s s WHERE s.id <= l.id AND s.id <= r.id)
  ORDER BY l.id, r.b;

DROP TABLE sc_l;
DROP TABLE sc_r;
DROP TABLE sc_s;
