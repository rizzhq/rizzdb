-- Frozen held-out compatibility corpus (Component 3): real-world multi-tenant SaaS + analytics
-- workload verified differentially against live PostgreSQL 19 across both `row` and `column` storage.
-- Exercises ENUMs, JSONB + LATERAL WITH ORDINALITY, DISTINCT ON, keyset tuple comparisons,
-- multi-column IN, FETCH FIRST WITH TIES + @tie-keys, INTERVAL / IANA TimeZone DST bucketing,
-- partial/expression unique indexes + ON CONFLICT, FK ON DELETE SET DEFAULT, UPDATE ... FROM,
-- DELETE ... USING, CTAS, ALTER TABLE NOT VALID / VALIDATE, BEGIN READ ONLY, PREPARE/EXECUTE,
-- COMMENT ON / pg_description, and TRUNCATE ... CASCADE.

DROP VIEW IF EXISTS ho_open_tickets;
DROP TABLE IF EXISTS ho_ticket_summary;
DROP TABLE IF EXISTS ho_ticket_staging;
DROP TABLE IF EXISTS ho_ticket_events;
DROP TABLE IF EXISTS ho_tickets;
DROP TABLE IF EXISTS ho_users;
DROP TABLE IF EXISTS ho_tenants;
DROP TYPE IF EXISTS ho_ticket_status;

CREATE TYPE ho_ticket_status AS ENUM ('open', 'triaged', 'resolved', 'closed');
ALTER TYPE ho_ticket_status ADD VALUE 'reopened' AFTER 'resolved';

-- Definition-order sorting & enum_range
SELECT enum_range(NULL::ho_ticket_status);

CREATE TABLE ho_tenants (
    id BIGINT PRIMARY KEY,
    slug TEXT NOT NULL UNIQUE,
    plan TEXT NOT NULL CHECK (plan IN ('free', 'pro', 'enterprise')),
    created_at TIMESTAMPTZ NOT NULL
);

CREATE TABLE ho_users (
    id BIGINT PRIMARY KEY,
    tenant_id BIGINT NOT NULL REFERENCES ho_tenants(id) ON DELETE CASCADE,
    email TEXT NOT NULL,
    display_name TEXT NOT NULL,
    deleted_at TIMESTAMPTZ
);

-- Partial expression unique index for soft-delete email uniqueness
CREATE UNIQUE INDEX ho_uq_active_user_email
    ON ho_users (tenant_id, lower(email))
    WHERE deleted_at IS NULL;

CREATE TABLE ho_tickets (
    id BIGINT PRIMARY KEY,
    tenant_id BIGINT NOT NULL REFERENCES ho_tenants(id) ON DELETE CASCADE,
    assignee_id BIGINT NOT NULL DEFAULT 0 REFERENCES ho_users(id) ON DELETE SET DEFAULT,
    status ho_ticket_status NOT NULL,
    priority INT NOT NULL CHECK (priority BETWEEN 1 AND 5),
    sla_window INTERVAL NOT NULL,
    daily_cutoff TIME NOT NULL,
    est_cost NUMERIC(12, 2) NOT NULL,
    created_at TIMESTAMPTZ NOT NULL
);

CREATE TABLE ho_ticket_events (
    id BIGINT PRIMARY KEY,
    ticket_id BIGINT NOT NULL REFERENCES ho_tickets(id) ON DELETE CASCADE,
    occurred_at TIMESTAMPTZ NOT NULL,
    payload JSONB NOT NULL
);

CREATE VIEW ho_open_tickets AS
    SELECT id, tenant_id, assignee_id, status, priority, created_at
    FROM ho_tickets
    WHERE status <> 'closed'::ho_ticket_status;

-- Transactional COMMENT ON across object kinds + pg_description / obj_description / col_description
COMMENT ON TABLE ho_tickets IS 'Multi-tenant support tickets';
COMMENT ON COLUMN ho_tickets.sla_window IS 'Target response interval';
COMMENT ON INDEX ho_uq_active_user_email IS 'Case-insensitive active email uniqueness per tenant';
COMMENT ON VIEW ho_open_tickets IS 'Non-closed tickets';
COMMENT ON TYPE ho_ticket_status IS 'Support ticket lifecycle status';

SELECT obj_description('ho_tickets'::regclass, 'pg_class'),
       col_description('ho_tickets'::regclass, 6),
       obj_description('ho_uq_active_user_email'::regclass, 'pg_class'),
       obj_description('ho_open_tickets'::regclass, 'pg_class');

INSERT INTO ho_tenants VALUES
    (1, 'acme', 'enterprise', TIMESTAMPTZ '2026-01-01 00:00:00+00'),
    (2, 'beta', 'pro',        TIMESTAMPTZ '2026-01-15 00:00:00+00');

-- User 0 serves as the default unassigned owner for ON DELETE SET DEFAULT
INSERT INTO ho_users VALUES
    (0,  1, 'unassigned@system.local', 'Unassigned', NULL),
    (10, 1, 'Alice@Acme.io',           'Alice',      NULL),
    (11, 1, 'alice@acme.io',           'Alice Old',  TIMESTAMPTZ '2026-02-01 00:00:00+00'),
    (12, 1, 'bob@acme.io',             'Bob',        NULL),
    (20, 2, 'carol@beta.io',           'Carol',      NULL),
    (21, 2, 'dave@beta.io',            'Dave',       NULL);

-- Upsert targeting partial expression unique index
INSERT INTO ho_users VALUES (99, 1, 'ALICE@ACME.IO', 'Alice Updated', NULL)
    ON CONFLICT (tenant_id, lower(email)) WHERE deleted_at IS NULL
    DO UPDATE SET display_name = EXCLUDED.display_name;

SELECT id, tenant_id, email, display_name FROM ho_users ORDER BY id;

INSERT INTO ho_tickets VALUES
    (101, 1, 10, 'open',     1, INTERVAL '4 hours',  TIME '17:00:00', 120.50, TIMESTAMPTZ '2026-03-08 06:30:00+00'),
    (102, 1, 12, 'triaged',  2, INTERVAL '1 day',    TIME '17:00:00', 250.00, TIMESTAMPTZ '2026-03-08 07:30:00+00'),
    (103, 1, 10, 'reopened', 1, INTERVAL '2 hours',  TIME '09:30:00',  80.00, TIMESTAMPTZ '2026-03-08 08:15:00+00'),
    (104, 1, 12, 'resolved', 3, INTERVAL '2 days',   TIME '12:00:00', 410.25, TIMESTAMPTZ '2026-03-09 10:00:00+00'),
    (201, 2, 20, 'open',     2, INTERVAL '6 hours',  TIME '18:00:00', 175.00, TIMESTAMPTZ '2026-03-08 07:45:00+00'),
    (202, 2, 21, 'closed',   4, INTERVAL '3 days',   TIME '16:00:00', 300.00, TIMESTAMPTZ '2026-03-09 14:00:00+00'),
    (203, 2, 20, 'triaged',  2, INTERVAL '12 hours', TIME '18:00:00', 210.00, TIMESTAMPTZ '2026-03-09 15:30:00+00');

INSERT INTO ho_ticket_events VALUES
    (1001, 101, TIMESTAMPTZ '2026-03-08 06:35:00+00', '{"actor":"alice","tags":["billing","urgent"]}'::jsonb),
    (1002, 101, TIMESTAMPTZ '2026-03-08 07:10:00+00', '{"actor":"bob","tags":["escalated"]}'::jsonb),
    (1003, 103, TIMESTAMPTZ '2026-03-08 08:20:00+00', '{"actor":"alice","tags":["regression","urgent"]}'::jsonb),
    (1004, 201, TIMESTAMPTZ '2026-03-08 08:00:00+00', '{"actor":"carol","tags":["onboarding"]}'::jsonb),
    (1005, 203, TIMESTAMPTZ '2026-03-09 16:00:00+00', '{"actor":"carol","tags":["billing","api"]}'::jsonb);

-- 1. LATERAL jsonb_array_elements_text WITH ORDINALITY
SELECT t.id, e.id AS event_id, tag.ord, tag.val
FROM ho_tickets t
JOIN ho_ticket_events e ON e.ticket_id = t.id
CROSS JOIN LATERAL jsonb_array_elements_text(e.payload->'tags') WITH ORDINALITY AS tag(val, ord)
WHERE e.payload ? 'tags'
ORDER BY t.id, e.id, tag.ord;

-- 2. Correlated LATERAL top-2 highest-priority tickets per tenant
SELECT tn.slug, top_t.id, top_t.priority, top_t.status
FROM ho_tenants tn
LEFT JOIN LATERAL (
    SELECT tk.id, tk.priority, tk.status
    FROM ho_tickets tk
    WHERE tk.tenant_id = tn.id
    ORDER BY tk.priority ASC, tk.id ASC
    LIMIT 2
) AS top_t ON true
ORDER BY tn.id, top_t.priority, top_t.id;

-- 3. SELECT DISTINCT ON (latest ticket per tenant)
SELECT DISTINCT ON (tenant_id) tenant_id, id, status, created_at
FROM ho_tickets
ORDER BY tenant_id ASC, created_at DESC, id DESC;

-- 4. Keyset tuple comparison pagination & multi-column IN
SELECT id, tenant_id, assignee_id, created_at
FROM ho_tickets
WHERE (created_at, id) > (TIMESTAMPTZ '2026-03-08 07:30:00+00', 102)
  AND (tenant_id, assignee_id) IN ((1, 10), (1, 12), (2, 20))
ORDER BY created_at ASC, id ASC;

-- 5. FETCH FIRST ... WITH TIES normalized by @tie-keys=1 (ties on priority=2)
-- @tie-keys=1
SELECT priority, id, tenant_id, status
FROM ho_tickets
ORDER BY priority ASC
FETCH FIRST 3 ROWS WITH TIES;

-- 6. IANA TimeZone DST spring-forward arithmetic + date_bin + generate_series + PERCENTILE_CONT
-- @tx
SET TIME ZONE 'America/New_York';
SELECT
    id,
    to_char(created_at AT TIME ZONE 'America/New_York', 'YYYY-MM-DD HH24:MI') AS ny_local,
    to_char((created_at + INTERVAL '1 day') AT TIME ZONE 'America/New_York', 'YYYY-MM-DD HH24:MI') AS ny_plus_1d,
    date_bin(INTERVAL '6 hours', created_at, TIMESTAMPTZ '2026-03-08 00:00:00+00') AS bin_6h
FROM ho_tickets
ORDER BY id;
RESET TIME ZONE;
-- @end_tx

SELECT
    gs.bucket,
    COUNT(t.id) AS ticket_cnt
FROM generate_series(
    TIMESTAMPTZ '2026-03-08 00:00:00+00',
    TIMESTAMPTZ '2026-03-09 12:00:00+00',
    INTERVAL '12 hours'
) AS gs(bucket)
LEFT JOIN ho_tickets t
    ON t.created_at >= gs.bucket AND t.created_at < gs.bucket + INTERVAL '12 hours'
GROUP BY gs.bucket
ORDER BY gs.bucket;

SELECT
    tenant_id,
    PERCENTILE_CONT(0.5) WITHIN GROUP (ORDER BY est_cost) AS median_cost,
    SUM(est_cost) AS total_cost
FROM ho_tickets
GROUP BY tenant_id
ORDER BY tenant_id;

-- 7. ON DELETE SET DEFAULT: deleting user 12 reassigns their tickets to default user 0
DELETE FROM ho_users WHERE id = 12;
SELECT id, assignee_id FROM ho_tickets WHERE tenant_id = 1 ORDER BY id;

-- 8. UPDATE ... FROM with multi-column SET + DELETE ... USING ... RETURNING
CREATE TABLE ho_ticket_staging (
    ticket_id BIGINT PRIMARY KEY,
    new_status ho_ticket_status NOT NULL,
    new_prio INT NOT NULL
);
INSERT INTO ho_ticket_staging VALUES (101, 'resolved', 3), (201, 'triaged', 1);

UPDATE ho_tickets AS t
SET (status, priority) = (s.new_status, s.new_prio)
FROM ho_ticket_staging AS s
WHERE t.id = s.ticket_id;

SELECT id, status, priority FROM ho_tickets WHERE id IN (101, 201) ORDER BY id;

DELETE FROM ho_ticket_events AS e
USING ho_ticket_staging AS s
WHERE e.ticket_id = s.ticket_id AND e.payload @> '{"tags":["onboarding"]}'::jsonb
RETURNING e.id, e.ticket_id;

-- 9. CTAS + ALTER TABLE ADD CONSTRAINT NOT VALID / VALIDATE CONSTRAINT
CREATE TABLE ho_ticket_summary AS
    SELECT tenant_id, COUNT(*) AS cnt, SUM(est_cost) AS total_cost
    FROM ho_tickets
    GROUP BY tenant_id;

ALTER TABLE ho_ticket_summary ADD CONSTRAINT ho_chk_pos CHECK (total_cost > 0) NOT VALID;
ALTER TABLE ho_ticket_summary VALIDATE CONSTRAINT ho_chk_pos;
SELECT tenant_id, cnt, total_cost FROM ho_ticket_summary ORDER BY tenant_id;

-- 10. BEGIN READ ONLY rejects writes with 25006
-- @tx
BEGIN READ ONLY;
SELECT COUNT(*) FROM ho_tickets;
-- @sqlstate
DELETE FROM ho_tickets WHERE id = 101;
ROLLBACK;
-- @end_tx

-- 11. SQL PREPARE / EXECUTE / DEALLOCATE
-- @tx
PREPARE ho_by_tenant(BIGINT, INT) AS
    SELECT id, status, priority FROM ho_tickets WHERE tenant_id = $1 AND priority <= $2 ORDER BY id;
EXECUTE ho_by_tenant(1, 2);
EXECUTE ho_by_tenant(2, 2);
DEALLOCATE ho_by_tenant;
-- @end_tx

-- 12. TRUNCATE ... CASCADE clears referencing tables atomically
TRUNCATE TABLE ho_tenants CASCADE;
SELECT (SELECT COUNT(*) FROM ho_tenants) AS t_cnt,
       (SELECT COUNT(*) FROM ho_users) AS u_cnt,
       (SELECT COUNT(*) FROM ho_tickets) AS tk_cnt,
       (SELECT COUNT(*) FROM ho_ticket_events) AS ev_cnt;

DROP VIEW ho_open_tickets;
DROP TABLE ho_ticket_summary;
DROP TABLE ho_ticket_staging;
DROP TABLE ho_ticket_events;
DROP TABLE ho_tickets;
DROP TABLE ho_users;
DROP TABLE ho_tenants;
DROP TYPE ho_ticket_status;
