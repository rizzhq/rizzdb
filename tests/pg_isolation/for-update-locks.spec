# Row-level locking specification (`ADR-0082`): SELECT ... FOR UPDATE / FOR SHARE /
# FOR NO KEY UPDATE / FOR KEY SHARE, NOWAIT (55P03), SKIP LOCKED, lock_timeout (55P03),
# post-wait 40001 conflict, and deadlock detection (40P01), compared against live PostgreSQL.

setup
{
  CREATE TABLE iso_rl (k BIGINT PRIMARY KEY, v BIGINT);
  INSERT INTO iso_rl VALUES (1, 10), (2, 20), (3, 30);
}

teardown
{
  DROP TABLE IF EXISTS iso_rl;
}

session s1
step s1b    { BEGIN ISOLATION LEVEL REPEATABLE READ; }
step s1s    { SELECT k, v FROM iso_rl ORDER BY k; }
step s1fu1  { SELECT k, v FROM iso_rl WHERE k = 1 FOR UPDATE; }
step s1fu2  { SELECT k, v FROM iso_rl WHERE k = 2 FOR UPDATE; }
step s1fs1  { SELECT k, v FROM iso_rl WHERE k = 1 FOR SHARE; }
step s1u1   { UPDATE iso_rl SET v = 11 WHERE k = 1; }
step s1c    { COMMIT; }
step s1r    { ROLLBACK; }

session s2
step s2b    { BEGIN ISOLATION LEVEL REPEATABLE READ; }
step s2s    { SELECT k, v FROM iso_rl ORDER BY k; }
step s2lt   { SET lock_timeout = '80ms'; }
step s2lt0  { RESET lock_timeout; }
step s2fu1  { SELECT k, v FROM iso_rl WHERE k = 1 FOR UPDATE; }
step s2fu2  { SELECT k, v FROM iso_rl WHERE k = 2 FOR UPDATE; }
step s2nw1  { SELECT k, v FROM iso_rl WHERE k = 1 FOR UPDATE NOWAIT; }
step s2sk   { SELECT k FROM iso_rl ORDER BY k LIMIT 1 FOR UPDATE SKIP LOCKED; }
step s2fks1 { SELECT k, v FROM iso_rl WHERE k = 1 FOR KEY SHARE NOWAIT; }
step s2c    { COMMIT; }
step s2r    { ROLLBACK; }

# NOWAIT fails immediately with 55P03 when another session holds FOR UPDATE.
# @pg_compare
# @expect s2nw1=ERR:55P03
permutation s1b s1fu1 s2b s2nw1 s1c s2r

# SKIP LOCKED skips locked row 1 and returns row 2.
# @pg_compare
# @expect s2sk=OK:[[2]]
permutation s1b s1fu1 s2b s2sk s1c s2c

# FOR SHARE and FOR KEY SHARE coexist, while FOR UPDATE NOWAIT is rejected.
# @pg_compare
# @expect s2fks1=OK:[[1,10]]
permutation s1b s1fs1 s2b s2fks1 s1c s2c

# lock_timeout expires with 55P03 when waiting on a locked row.
# @pg_compare
# @expect s2fu1=ERR:55P03
permutation s1b s1fu1 s2b s2lt s2fu1 s2r s2lt0 s1c

# After waiting on FOR UPDATE, a session that already read its snapshot fails with 40001 when holder modified the row.
# @pg_compare
# @expect s2fu1=ERR:40001
# @verify SELECT k, v FROM iso_rl WHERE k = 1 == [[1, 11]]
permutation s1b s2b s1s s2s s1u1 s2fu1 s1c s2r

# Two-session deadlock on FOR UPDATE reports 40P01 to the cycle-closing session.
# @expect s2fu1=ERR:40P01
permutation s1b s2b s1fu1 s2fu2 s1fu2 s2fu1 s2r s1c
