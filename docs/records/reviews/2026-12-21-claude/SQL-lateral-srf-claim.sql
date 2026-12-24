-- SQL: docs/postgresql-compatibility.md section 2 lists "`unnest`, `generate_subscripts`, `LATERAL` SRF joins" as Supported.
-- Every FROM-clause SRF that references a column of a preceding FROM item (the definition of a LATERAL SRF join) fails.
DROP TABLE IF EXISTS lat_ar;
CREATE TABLE lat_ar (id int primary key, xs int[]);
INSERT INTO lat_ar VALUES (1, ARRAY[10,20]), (2, ARRAY[30]), (3, ARRAY[]::int[]);
-- works (target-list SRF):
SELECT id, unnest(xs) FROM lat_ar ORDER BY 1, 2;
-- PG: (1,10),(1,20),(2,30) for the first three; all fail here
SELECT a.id, x FROM lat_ar a, unnest(a.xs) AS x ORDER BY 1, 2;
SELECT a.id, x FROM lat_ar a, LATERAL unnest(a.xs) AS x ORDER BY 1, 2;
SELECT a.id, x FROM lat_ar a CROSS JOIN LATERAL unnest(a.xs) AS x ORDER BY 1, 2;
SELECT a.id, x FROM lat_ar a LEFT JOIN LATERAL unnest(a.xs) AS x ON true ORDER BY 1, 2;
SELECT a.id, g FROM lat_ar a, generate_series(1, a.id) AS g ORDER BY 1, 2;
SELECT a.id, s FROM lat_ar a, generate_subscripts(a.xs, 1) AS s ORDER BY 1, 2;
DROP TABLE lat_ar;
