# Adapted from PostgreSQL pg_isolation: refs/postgres/src/test/isolation/specs/delete-abort-savept.spec
# Tests concurrent DELETE / UPDATE combined with SAVEPOINT and ROLLBACK TO SAVEPOINT under Snapshot Isolation.
#
# @skip[non-goal:read-committed-row-locks]: SELECT ... FOR KEY SHARE / FOR UPDATE row-level lock upgrade tests (ADR-0005 optimistic SI)
# @skip[non-goal:read-committed-row-locks]: eval-plan-qual*, deadlock-*, lock-*, tuplelock-* pessimistic row-lock specs

setup
{
  CREATE TABLE iso_sp_foo (k BIGINT PRIMARY KEY, val BIGINT);
  INSERT INTO iso_sp_foo VALUES (1, 10), (2, 20);
}

teardown
{
  DROP TABLE IF EXISTS iso_sp_foo;
}

session s1
step s1b    { BEGIN ISOLATION LEVEL REPEATABLE READ; }
step s1s    { SELECT k, val FROM iso_sp_foo ORDER BY k; }
step s1u2   { UPDATE iso_sp_foo SET val = 200 WHERE k = 2; }
step s1svp  { SAVEPOINT f; }
step s1d1   { DELETE FROM iso_sp_foo WHERE k = 1; }
step s1r    { ROLLBACK TO SAVEPOINT f; }
step s1c    { COMMIT; }

session s2
step s2b    { BEGIN ISOLATION LEVEL REPEATABLE READ; }
step s2s    { SELECT k, val FROM iso_sp_foo ORDER BY k; }
step s2u1   { UPDATE iso_sp_foo SET val = 101 WHERE k = 1; }
step s2u2   { UPDATE iso_sp_foo SET val = 202 WHERE k = 2; }
step s2c    { COMMIT; }

# s1 deletes row 1 inside savepoint then rolls back to savepoint; s2 updates row 1 concurrently -> both commit (reverted delete leaves no conflict on row 1)
# @pg_compare
# @verify SELECT k, val FROM iso_sp_foo ORDER BY k == [[1, 101], [2, 200]]
permutation s1b s2b s1s s2s s1u2 s1svp s1d1 s1r s2u1 s1c s2c

# s1 deletes row 1 inside savepoint, s2 updates row 1 before s1 rolls back savepoint -> both commit cleanly
# @verify SELECT k, val FROM iso_sp_foo ORDER BY k == [[1, 101], [2, 200]]
permutation s1b s2b s1s s2s s1u2 s1svp s1d1 s2u1 s1r s1c s2c

# s1 keeps outer update on row 2 while rolling back inner savepoint delete on row 1; concurrent s2 update on row 2 waits for s1c then conflicts (40001)
# @expect s2u2=ERR:40001
# @verify SELECT k, val FROM iso_sp_foo ORDER BY k == [[1, 10], [2, 200]]
permutation s1b s2b s1s s2s s1u2 s1svp s1d1 s1r s2u2 s1c s2c
