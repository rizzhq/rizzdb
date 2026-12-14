-- Scoping rules of the FROM clause's namespace (ADR-0068), against PostgreSQL: NATURAL JOIN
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

DROP TABLE sc_l;
DROP TABLE sc_r;
DROP TABLE sc_s;
