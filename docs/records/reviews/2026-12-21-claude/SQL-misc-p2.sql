-- SQL: minor (P2) defects, one block each. Run: psql -a -f SQL-misc-p2.sql

-- (a) ALTER TABLE ADD COLUMN serial: silently a plain nullable int (PG: sequence + NOT NULL + backfill 1..n)
DROP TABLE IF EXISTS m_ser;
CREATE TABLE m_ser (id int primary key);
INSERT INTO m_ser VALUES (1), (2);
ALTER TABLE m_ser ADD COLUMN s serial;
INSERT INTO m_ser (id) VALUES (3);
SELECT * FROM m_ser ORDER BY id;          -- PG: s = 1,2,3; here NULL,NULL,NULL
DROP TABLE m_ser;

-- (b) postfix ISNULL / NOTNULL parsed as column aliases (PG: f, t)
SELECT 1 ISNULL, 1 NOTNULL;

-- (c) NUMERIC scale accumulation: tiny values overflow (PG: 15.625...)
SELECT (10.0/4) * (10.0/4) * (10.0/4);
SELECT 1.5::numeric(38,20) * 1.5::numeric(38,20);

-- (d) documented JSON-path bitmap syntax (user-guide.md section 3, postgresql-compatibility.md line 80) is a syntax error
DROP TABLE IF EXISTS m_products;
CREATE TABLE m_products (id INT PRIMARY KEY, name TEXT NOT NULL, category_id INT NOT NULL, brand TEXT NOT NULL,
    price_cents INT NOT NULL, specs JSONB NOT NULL) WITH (storage = 'column');
CREATE INDEX idx_products_facets ON m_products USING BITMAP (category_id, brand, price_cents BANDS (2000, 5000, 10000, 20000), specs.color);
CREATE INDEX idx_products_json ON m_products USING BITMAP (specs);   -- the form that actually works (ADR-0049)
DROP TABLE m_products;

-- (e) float8 text output never uses exponent form (PG: 1e+21, 1e-320); 1e-400 silently underflows to 0 (PG: 22003)
SELECT 1e21::float8, 1e-320::float8 = 0 AS is_zero, length((1e-320::float8)::text) AS len, 1e-400::float8;

-- (f) now() / current_timestamp typed timestamp without time zone (PG: timestamp with time zone)
SELECT pg_typeof(now()), pg_typeof(current_timestamp);

-- (g) uuid = text column compares as raw text instead of erroring (PG: operator does not exist: uuid = text)
DROP TABLE IF EXISTS m_u; DROP TABLE IF EXISTS m_t;
CREATE TABLE m_u (id uuid primary key); CREATE TABLE m_t (t text);
INSERT INTO m_u VALUES ('a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11');
INSERT INTO m_t VALUES ('A0EEBC99-9C0B-4EF8-BB6D-6BB9BD380A11'), ('a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11');
SELECT count(*) FROM m_u JOIN m_t ON m_u.id = m_t.t;          -- 1 (text compare); with t::uuid it is 2
SELECT count(*) FROM m_u JOIN m_t ON m_u.id = m_t.t::uuid;
DROP TABLE m_u; DROP TABLE m_t;

-- (h) DROP TABLE ... CASCADE / TRUNCATE ... CASCADE are parsed, then fail with an FK error instead of cascading or 0A000
DROP TABLE IF EXISTS m_child; DROP TABLE IF EXISTS m_parent;
CREATE TABLE m_parent (id int primary key);
CREATE TABLE m_child (id int primary key, p int REFERENCES m_parent(id));
INSERT INTO m_parent VALUES (1); INSERT INTO m_child VALUES (1, 1);
TRUNCATE m_parent CASCADE;
DROP TABLE m_parent CASCADE;
DROP TABLE m_child; DROP TABLE m_parent;

-- (i) WITH RECURSIVE + outer LIMIT is not lazy: runs until the statement timeout (PG returns 5 rows at once)
-- (bounded only by the server's --statement-timeout-secs; `SET statement_timeout` itself is rejected as unsupported)
WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r) SELECT n FROM r LIMIT 5;
