# Adapted from PostgreSQL pg_isolation: refs/postgres/src/test/isolation/specs/horizons.spec
# Tests MVCC snapshot visibility horizon stability across concurrent INSERT, UPDATE, DELETE,
# COMMIT, and ROLLBACK across three sessions (verified byte-for-byte against live PostgreSQL 16 RR).
#
# @skip[non-goal:pg-vacuum-freeze]: VACUUM / HOT pruning / catalog xmin horizon internals in upstream horizons.spec

setup
{
  CREATE TABLE iso_hz (k BIGINT PRIMARY KEY, v BIGINT);
  INSERT INTO iso_hz VALUES (1, 10), (2, 20), (3, 30);
}

teardown
{
  DROP TABLE IF EXISTS iso_hz;
}

session s1
step s1b  { BEGIN ISOLATION LEVEL REPEATABLE READ; }
step s1r1 { SELECT k, v FROM iso_hz ORDER BY k; }
step s1r2 { SELECT COUNT(*), SUM(v) FROM iso_hz; }
step s1c  { COMMIT; }

session s2
step s2b   { BEGIN ISOLATION LEVEL REPEATABLE READ; }
step s2ins { INSERT INTO iso_hz VALUES (4, 40); }
step s2upd { UPDATE iso_hz SET v = 200 WHERE k = 2; }
step s2del { DELETE FROM iso_hz WHERE k = 1; }
step s2c   { COMMIT; }
step s2ab  { ROLLBACK; }

session s3
step s3b   { BEGIN ISOLATION LEVEL REPEATABLE READ; }
step s3r1  { SELECT k, v FROM iso_hz ORDER BY k; }
step s3upd { UPDATE iso_hz SET v = 300 WHERE k = 3; }
step s3c   { COMMIT; }

# s1 holds an old snapshot while s2 commits insert/update/delete and s3 commits another update.
# s1 must keep reading the exact original 3 rows; s3 (started after s2) sees s2's commit; independent reader sees both.
# @pg_compare
# @verify SELECT k, v FROM iso_hz ORDER BY k == [[2, 200], [3, 300], [4, 40]]
permutation s1b s1r1 s2b s2ins s2upd s2del s2c s3b s3r1 s3upd s3c s1r1 s1r2 s1c

# Aborted s2 modifications are never visible to s1, s3, or post-commit readers.
# @pg_compare
# @verify SELECT k, v FROM iso_hz ORDER BY k == [[1, 10], [2, 20], [3, 300]]
permutation s1b s1r1 s2b s2ins s2upd s2del s3b s3r1 s2ab s3upd s3c s1r1 s1c
