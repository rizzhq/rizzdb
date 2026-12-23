-- Adapted from PostgreSQL pg_regress: uuid.sql & timestamptz.sql
-- Covers native UUID (OID 2950, UUID[] 2951), gen_random_uuid(),
-- TIMESTAMPTZ / TIMESTAMP WITH TIME ZONE (OID 1184, TIMESTAMPTZ[] 1185),
-- typed string literals, casts, ordering, indexing, and error SQLSTATEs.

DROP TABLE IF EXISTS tz_uuid_items;

CREATE TABLE tz_uuid_items (
    id UUID PRIMARY KEY,
    created_at TIMESTAMPTZ NOT NULL,
    updated_at TIMESTAMP WITH TIME ZONE,
    tags UUID[],
    stamps TIMESTAMPTZ[]
);

-- Canonical lowercase normalization and UTC offset normalization
INSERT INTO tz_uuid_items (id, created_at, updated_at, tags, stamps) VALUES
    (
        'A0EEBC99-9C0B-4EF8-BB6D-6BB9BD380A11',
        '2025-06-15 12:30:00+02:00',
        '2025-06-15 08:30:00-02:00',
        ARRAY['a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11'::uuid, '00000000-0000-0000-0000-000000000001'::uuid],
        ARRAY['2025-06-15 10:30:00+00'::timestamptz]
    ),
    (
        '00000000-0000-0000-0000-000000000002',
        '2025-06-15 10:30:00Z',
        NULL,
        NULL,
        NULL
    ),
    (
        'ffffffff-ffff-4fff-bfff-ffffffffffff',
        '2025-06-15 10:30:00.123456+00',
        '2025-06-15 15:00:00+04:30',
        ARRAY[]::uuid[],
        ARRAY[]::timestamptz[]
    );

-- Ordering, equality, and NULL handling on UUID and TIMESTAMPTZ
SELECT id, created_at, updated_at, tags, stamps
  FROM tz_uuid_items
  ORDER BY id;

SELECT id
  FROM tz_uuid_items
  WHERE id = UUID 'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11';

SELECT id
  FROM tz_uuid_items
  WHERE created_at = TIMESTAMPTZ '2025-06-15 10:30:00+00'
  ORDER BY id;

SELECT id, created_at = updated_at AS same_instant
  FROM tz_uuid_items
  ORDER BY id;

-- Typed literals, casts, pg_typeof, and DATE_TRUNC preserving TIMESTAMPTZ
SELECT
    pg_typeof(UUID 'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11'),
    pg_typeof(TIMESTAMPTZ '2025-06-15 10:30:00+00'),
    pg_typeof(TIMESTAMP WITH TIME ZONE '2025-06-15 10:30:00+00'),
    pg_typeof(ARRAY['a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11'::uuid]),
    pg_typeof(ARRAY['2025-06-15 10:30:00+00'::timestamptz]),
    pg_typeof(gen_random_uuid()),
    pg_typeof(date_trunc('hour', TIMESTAMPTZ '2025-06-15 10:30:45+00'));

SELECT
    date_trunc('hour', TIMESTAMPTZ '2025-06-15 10:30:45+00'),
    date_trunc('day', TIMESTAMPTZ '2025-06-15 10:30:45+00'),
    CAST('A0EEBC99-9C0B-4EF8-BB6D-6BB9BD380A11' AS UUID),
    CAST('2025-06-15 12:30:00+02' AS TIMESTAMPTZ);

-- gen_random_uuid() returns valid non-null distinct RFC 4122 v4 UUIDs
SELECT
    length(gen_random_uuid()::text) AS uuid_len,
    substr(gen_random_uuid()::text, 15, 1) AS version_nibble,
    gen_random_uuid() <> gen_random_uuid() AS distinct_vals;

-- UUID DEFAULT gen_random_uuid()
CREATE TABLE uuid_auto (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    label TEXT NOT NULL
);
INSERT INTO uuid_auto (label) VALUES ('a'), ('b'), ('c');
SELECT count(*) AS total, count(DISTINCT id) AS unique_ids FROM uuid_auto;

-- Invalid UUID syntax (including multi-byte UTF-8) returns 22P02
-- @sqlstate
SELECT 'not-a-valid-uuid'::uuid;
-- @sqlstate
SELECT 'aaaaaaaaé'::uuid;

-- Invalid TIMESTAMPTZ syntax (including multi-byte UTF-8) returns 22007
-- @sqlstate
SELECT 'not-a-timestamp'::timestamptz;
-- @sqlstate
SELECT '2026-01-01 00:00:00+éé'::timestamptz;

DROP TABLE uuid_auto;
DROP TABLE tz_uuid_items;
