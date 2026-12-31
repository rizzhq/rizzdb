-- Adapted from PostgreSQL pg_regress: refs/postgres/src/test/regress/sql/insert_conflict.sql
-- Covers ON CONFLICT DO NOTHING, ON CONFLICT (cols) DO UPDATE SET EXCLUDED.*, WHERE filters,
-- secondary UNIQUE targets, RETURNING, and SQLSTATE 21000 duplicate-row-in-same-command errors.

-- @skip[non-goal:exclude-constraint]: ON CONFLICT ON CONSTRAINT exclusion_constraint
-- @skip[planned:IS-0020]: partitioned table ON CONFLICT routing
-- @skip[non-goal:trigger]: BEFORE/AFTER triggers firing on upsert

DROP TABLE IF EXISTS pg_ic_tbl;
CREATE TABLE pg_ic_tbl (
    id BIGINT PRIMARY KEY,
    code TEXT UNIQUE,
    val BIGINT NOT NULL,
    note TEXT
);

INSERT INTO pg_ic_tbl VALUES (1, 'a', 10, 'init');
INSERT INTO pg_ic_tbl VALUES (2, 'b', 20, 'init');

-- ON CONFLICT DO NOTHING (untargeted and targeted)
INSERT INTO pg_ic_tbl VALUES (1, 'a2', 99, 'skip') ON CONFLICT DO NOTHING;
INSERT INTO pg_ic_tbl VALUES (3, 'b', 99, 'skip') ON CONFLICT (code) DO NOTHING;
INSERT INTO pg_ic_tbl VALUES (3, 'c', 30, 'new') ON CONFLICT DO NOTHING;
SELECT id, code, val, note FROM pg_ic_tbl ORDER BY id;

-- ON CONFLICT (pk) DO UPDATE referencing both target and EXCLUDED columns
INSERT INTO pg_ic_tbl VALUES (1, 'a', 5, 'bumped')
  ON CONFLICT (id) DO UPDATE
  SET val = pg_ic_tbl.val + EXCLUDED.val,
      note = EXCLUDED.note;

-- ON CONFLICT (unique_col) DO UPDATE
INSERT INTO pg_ic_tbl VALUES (99, 'b', 7, 'by_code')
  ON CONFLICT (code) DO UPDATE
  SET val = pg_ic_tbl.val + EXCLUDED.val,
      note = EXCLUDED.note;

SELECT id, code, val, note FROM pg_ic_tbl ORDER BY id;

-- ON CONFLICT DO UPDATE with WHERE filter (conditional update)
INSERT INTO pg_ic_tbl VALUES (1, 'a', 100, 'should_skip')
  ON CONFLICT (id) DO UPDATE
  SET val = EXCLUDED.val, note = EXCLUDED.note
  WHERE pg_ic_tbl.val > 50;

INSERT INTO pg_ic_tbl VALUES (1, 'a', 100, 'should_apply')
  ON CONFLICT (id) DO UPDATE
  SET val = EXCLUDED.val, note = EXCLUDED.note
  WHERE pg_ic_tbl.val < 50;

SELECT id, code, val, note FROM pg_ic_tbl ORDER BY id;

-- ON CONFLICT with RETURNING
INSERT INTO pg_ic_tbl VALUES (2, 'b', 200, 'ret_upd'), (4, 'd', 40, 'ret_ins')
  ON CONFLICT (id) DO UPDATE
  SET val = EXCLUDED.val, note = EXCLUDED.note
  RETURNING id, code, val, note;

INSERT INTO pg_ic_tbl VALUES (1, 'a', 1, 'ignored'), (5, 'e', 50, 'inserted')
  ON CONFLICT (id) DO NOTHING
  RETURNING id, code, val;

-- Affecting the same row twice in a single ON CONFLICT DO UPDATE command must fail with 21000
-- @sqlstate
INSERT INTO pg_ic_tbl VALUES (1, 'a', 1, 'dup1'), (1, 'a', 2, 'dup2')
  ON CONFLICT (id) DO UPDATE SET val = EXCLUDED.val;

-- Non-conflicting vs duplicate in ON CONFLICT DO NOTHING succeeds and keeps first row
INSERT INTO pg_ic_tbl VALUES (6, 'f', 60, 'first'), (6, 'f', 61, 'second')
  ON CONFLICT (id) DO NOTHING;

SELECT id, code, val, note FROM pg_ic_tbl ORDER BY id;

-- Partial unique index inference predicate
DROP TABLE IF EXISTS pg_ic_partial;
CREATE TABLE pg_ic_partial (
    id BIGINT PRIMARY KEY,
    tag TEXT NOT NULL,
    active BOOLEAN NOT NULL,
    hits BIGINT NOT NULL
);
CREATE UNIQUE INDEX pg_ic_partial_active_idx ON pg_ic_partial (tag) WHERE active;
INSERT INTO pg_ic_partial VALUES (1, 'alpha', true, 1), (2, 'alpha', false, 1);
INSERT INTO pg_ic_partial VALUES (3, 'alpha', true, 5)
  ON CONFLICT (tag) WHERE active DO UPDATE
  SET hits = pg_ic_partial.hits + EXCLUDED.hits;
INSERT INTO pg_ic_partial VALUES (4, 'alpha', false, 9)
  ON CONFLICT (tag) WHERE active DO NOTHING;
SELECT id, tag, active, hits FROM pg_ic_partial ORDER BY id;
DROP TABLE pg_ic_partial;

DROP TABLE pg_ic_tbl;
