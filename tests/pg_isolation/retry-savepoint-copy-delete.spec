# ADR-0082 lock-wait retry combined with SAVEPOINT, DELETE, and multi-row writes,
# compared against live PostgreSQL 19.

setup
{
  CREATE TABLE iso_retry_sp (k BIGINT PRIMARY KEY, v BIGINT NOT NULL);
  INSERT INTO iso_retry_sp VALUES (1, 10), (2, 20), (3, 30);
}

teardown
{
  DROP TABLE IF EXISTS iso_retry_sp;
}

session s1
step s1b      { BEGIN ISOLATION LEVEL REPEATABLE READ; }
step s1u1     { UPDATE iso_retry_sp SET v = v + 5 WHERE k = 1; }
step s1d2     { DELETE FROM iso_retry_sp WHERE k = 2; }
step s1sp     { SAVEPOINT sp1; }
step s1u3     { UPDATE iso_retry_sp SET v = 300 WHERE k = 3; }
step s1rbsp   { ROLLBACK TO SAVEPOINT sp1; }
step s1c      { COMMIT; }
step s1r      { ROLLBACK; }

session s2
step s2u1_ac  { UPDATE iso_retry_sp SET v = v + 7 WHERE k = 1; }
step s2d1_ac  { DELETE FROM iso_retry_sp WHERE k = 1; }
step s2u2_ac  { UPDATE iso_retry_sp SET v = v + 1 WHERE k = 2; }
step s2u3_ac  { UPDATE iso_retry_sp SET v = v + 1 WHERE k = 3; }

# Autocommit UPDATE waits on s1's exclusive lock, then retries against s1's committed row (10 + 5 + 7 = 22).
# @pg_compare
# @verify SELECT k, v FROM iso_retry_sp WHERE k = 1 == [[1, 22]]
permutation s1b s1u1 s2u1_ac s1c

# Autocommit DELETE waits on s1's lock, retries after s1 commits, and deletes the updated row cleanly.
# @pg_compare
# @verify SELECT k, v FROM iso_retry_sp WHERE k = 1 == []
permutation s1b s1u1 s2d1_ac s1c

# Autocommit UPDATE waits on s1's DELETE; once s1 commits, retry sees 0 matching rows cleanly.
# @pg_compare
# @verify SELECT k, v FROM iso_retry_sp WHERE k = 2 == []
permutation s1b s1d2 s2u2_ac s1c

# Autocommit UPDATE waits on s1's savepoint-locked row 3; once s1 rolls back to savepoint and commits, retry updates original value (30 + 1 = 31).
# @pg_compare
# @verify SELECT k, v FROM iso_retry_sp WHERE k = 3 == [[3, 31]]
permutation s1b s1sp s1u3 s2u3_ac s1rbsp s1c
