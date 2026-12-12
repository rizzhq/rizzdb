# Adapted from PostgreSQL pg_isolation: refs/postgres/src/test/isolation/specs/fk-snapshot.spec
# Tests Snapshot Isolation (REPEATABLE READ) visibility of parent rows vs concurrent child INSERTs.
#
# @skip[planned:ISS-0020]: partitioned parent/child FK tables in fk-snapshot.spec
# @skip[non-goal:deferrable-constraint]: INITIALLY DEFERRED FK checks in fk-snapshot.spec

setup
{
  CREATE TABLE iso_fks_p (a BIGINT PRIMARY KEY);
  CREATE TABLE iso_fks_c (id BIGINT PRIMARY KEY, a BIGINT REFERENCES iso_fks_p(a) ON DELETE CASCADE);
  INSERT INTO iso_fks_p VALUES (1);
  INSERT INTO iso_fks_c VALUES (1, 1);
}

teardown
{
  DROP TABLE IF EXISTS iso_fks_c;
  DROP TABLE IF EXISTS iso_fks_p;
}

session s1
step s1b    { BEGIN ISOLATION LEVEL REPEATABLE READ; }
step s1sp   { SELECT a FROM iso_fks_p ORDER BY a; }
step s1sc   { SELECT id, a FROM iso_fks_c ORDER BY id; }
step s1ic2  { INSERT INTO iso_fks_c VALUES (2, 2); }
step s1c    { COMMIT; }
step s1r    { ROLLBACK; }

session s2
step s2b    { BEGIN ISOLATION LEVEL REPEATABLE READ; }
step s2ip2  { INSERT INTO iso_fks_p VALUES (2); }
step s2dp1  { DELETE FROM iso_fks_p WHERE a = 1; }
step s2c    { COMMIT; }

# s1 takes RR snapshot before s2 inserts parent=2 and commits; s1 still does not see parent=2 in SELECT.
# Inserting child referencing parent=2 under s1's older snapshot is rejected (23503) because parent=2 is invisible to s1's snapshot.
# @expect s1ic2=ERR:23503
# @verify SELECT a FROM iso_fks_p ORDER BY a == [[1], [2]]
# @verify SELECT id, a FROM iso_fks_c ORDER BY id == [[1, 1]]
permutation s1b s1sp s2b s2ip2 s2c s1sp s1ic2 s1r

# s2 inserts parent=2 and commits BEFORE s1 begins -> s1 sees parent=2 and child insert succeeds (exact PG 16 RR parity)
# @pg_compare
# @verify SELECT a FROM iso_fks_p ORDER BY a == [[1], [2]]
# @verify SELECT id, a FROM iso_fks_c ORDER BY id == [[1, 1], [2, 2]]
permutation s2b s2ip2 s2c s1b s1sp s1ic2 s1c

# s1 takes RR snapshot seeing (1), s2 deletes parent=1 (cascading child=1) and commits; s1's snapshot stays stable
# @pg_compare
# @verify SELECT a FROM iso_fks_p ORDER BY a == []
# @verify SELECT id, a FROM iso_fks_c ORDER BY id == []
permutation s1b s1sp s1sc s2b s2dp1 s2c s1sp s1sc s1c
