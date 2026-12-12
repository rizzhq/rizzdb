# Adapted from PostgreSQL pg_isolation: refs/postgres/src/test/isolation/specs/insert-conflict-do-update.spec
# Tests concurrent INSERT ... ON CONFLICT DO UPDATE under Snapshot Isolation (PK & UNIQUE targets).
#
# @skip[non-goal:read-committed-row-locks]: PG READ COMMITTED EvalPlanQual retry on concurrent upsert (ADR-0005 optimistic SI)
# @skip[non-goal:ssi-serializable]: insert-conflict-serializable.spec SSI predicate-lock conflict tests

setup
{
  CREATE TABLE iso_icdu (k BIGINT PRIMARY KEY, code TEXT UNIQUE, val BIGINT);
  INSERT INTO iso_icdu VALUES (1, 'alpha', 10);
}

teardown
{
  DROP TABLE IF EXISTS iso_icdu;
}

session s1
step s1b   { BEGIN ISOLATION LEVEL REPEATABLE READ; }
step s1s   { SELECT k, code, val FROM iso_icdu ORDER BY k; }
step up1   { INSERT INTO iso_icdu VALUES (1, 'alpha', 5) ON CONFLICT (k) DO UPDATE SET val = iso_icdu.val + EXCLUDED.val; }
step ins1  { INSERT INTO iso_icdu VALUES (2, 'beta', 20) ON CONFLICT (code) DO UPDATE SET val = EXCLUDED.val; }
step c1    { COMMIT; }
step a1    { ROLLBACK; }

session s2
step s2b   { BEGIN ISOLATION LEVEL REPEATABLE READ; }
step s2s   { SELECT k, code, val FROM iso_icdu ORDER BY k; }
step up2   { INSERT INTO iso_icdu VALUES (1, 'alpha', 7) ON CONFLICT (k) DO UPDATE SET val = iso_icdu.val + EXCLUDED.val; }
step ins2  { INSERT INTO iso_icdu VALUES (3, 'beta', 30) ON CONFLICT (code) DO UPDATE SET val = EXCLUDED.val; }
step c2    { COMMIT; }

# Concurrent upsert on existing PK: first committer wins, second gets 40001 (prevents lost update P4)
# @expect c2=ERR:40001
# @verify SELECT k, code, val FROM iso_icdu ORDER BY k == [[1, "alpha", 15]]
permutation s1b s2b s1s s2s up1 up2 c1 c2

# Concurrent upsert on new row sharing UNIQUE(code): first committer wins, second gets 40001
# @expect c2=ERR:40001
# @verify SELECT k, code, val FROM iso_icdu ORDER BY k == [[1, "alpha", 10], [2, "beta", 20]]
permutation s1b s2b s1s s2s ins1 ins2 c1 c2

# First session aborts -> second upsert commits cleanly
# @verify SELECT k, code, val FROM iso_icdu ORDER BY k == [[1, "alpha", 17]]
permutation s1b s2b s1s s2s up1 up2 a1 c2

# Sequential upserts across transactions -> exact PG 16 RR parity
# @pg_compare
# @verify SELECT k, code, val FROM iso_icdu ORDER BY k == [[1, "alpha", 22]]
permutation s1b up1 c1 s2b up2 c2
