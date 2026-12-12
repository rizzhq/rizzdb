# Adapted from PostgreSQL pg_isolation: refs/postgres/src/test/isolation/specs/insert-conflict-do-nothing.spec
# Tests concurrent INSERT ... ON CONFLICT DO NOTHING under Snapshot Isolation across commit and abort interleavings.
#
# @skip[non-goal:read-committed-row-locks]: PG READ COMMITTED speculative insertion blocking (ADR-0005 optimistic SI)

setup
{
  CREATE TABLE iso_icdn (k BIGINT PRIMARY KEY, val TEXT);
}

teardown
{
  DROP TABLE IF EXISTS iso_icdn;
}

session s1
step s1b  { BEGIN ISOLATION LEVEL REPEATABLE READ; }
step s1s  { SELECT k, val FROM iso_icdn ORDER BY k; }
step dn1  { INSERT INTO iso_icdn VALUES (1, 'donothing1') ON CONFLICT DO NOTHING; }
step c1   { COMMIT; }
step a1   { ROLLBACK; }

session s2
step s2b  { BEGIN ISOLATION LEVEL REPEATABLE READ; }
step s2s  { SELECT k, val FROM iso_icdn ORDER BY k; }
step dn2  { INSERT INTO iso_icdn VALUES (1, 'donothing2') ON CONFLICT DO NOTHING; }
step c2   { COMMIT; }

# Both sessions snapshot empty table and insert same key: s1 commits first -> s2 gets 40001 write conflict (no duplicate)
# @expect c2=ERR:40001
# @verify SELECT k, val FROM iso_icdn ORDER BY k == [[1, "donothing1"]]
permutation s1b s2b s1s s2s dn1 dn2 c1 c2

# s1 rolls back -> s2 commits its inserted row cleanly
# @verify SELECT k, val FROM iso_icdn ORDER BY k == [[1, "donothing2"]]
permutation s1b s2b s1s s2s dn1 dn2 a1 c2

# Sequential commit then DO NOTHING in a new snapshot -> exact PG 16 RR parity
# @pg_compare
# @verify SELECT k, val FROM iso_icdn ORDER BY k == [[1, "donothing1"]]
permutation s1b dn1 c1 s2b dn2 s2s c2
