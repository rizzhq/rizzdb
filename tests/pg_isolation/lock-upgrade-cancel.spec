# Row lock upgrade (FOR SHARE -> FOR UPDATE), deadlock detection (40P01), lock_timeout (55P03),
# and concurrent lock upgrade + DELETE interactions (`ADR-0082`).

setup
{
  CREATE TABLE iso_upg (k BIGINT PRIMARY KEY, v BIGINT NOT NULL);
  INSERT INTO iso_upg VALUES (1, 10), (2, 20);
}

teardown
{
  DROP TABLE IF EXISTS iso_upg;
}

session s1
step s1b    { BEGIN ISOLATION LEVEL REPEATABLE READ; }
step s1fs1  { SELECT k, v FROM iso_upg WHERE k = 1 FOR SHARE; }
step s1fu1  { SELECT k, v FROM iso_upg WHERE k = 1 FOR UPDATE; }
step s1d1   { DELETE FROM iso_upg WHERE k = 1; }
step s1c    { COMMIT; }
step s1r    { ROLLBACK; }

session s2
step s2b    { BEGIN ISOLATION LEVEL REPEATABLE READ; }
step s2lt   { SET lock_timeout = '80ms'; }
step s2lt0  { RESET lock_timeout; }
step s2fs1  { SELECT k, v FROM iso_upg WHERE k = 1 FOR SHARE; }
step s2fu1  { SELECT k, v FROM iso_upg WHERE k = 1 FOR UPDATE; }
step s2nw1  { SELECT k, v FROM iso_upg WHERE k = 1 FOR UPDATE NOWAIT; }
step s2c    { COMMIT; }
step s2r    { ROLLBACK; }

# Both sessions acquire FOR SHARE; s2's NOWAIT upgrade fails immediately with 55P03 while s1 still holds FOR SHARE.
# @pg_compare
# @expect s2nw1=ERR:55P03
permutation s1b s2b s1fs1 s2fs1 s2nw1 s2r s1c

# Both sessions acquire FOR SHARE; s2's blocking upgrade hits lock_timeout (55P03), then s1 upgrades and deletes cleanly.
# @pg_compare
# @expect s2fu1=ERR:55P03
# @verify SELECT k, v FROM iso_upg WHERE k = 1 == []
permutation s1b s2b s1fs1 s2fs1 s2lt s2fu1 s2r s2lt0 s1fu1 s1d1 s1c

# Classic lock-upgrade deadlock: both hold FOR SHARE on row 1, then both upgrade to FOR UPDATE -> 40P01.
# @expect s2fu1=ERR:40P01
permutation s1b s2b s1fs1 s2fs1 s1fu1 s2fu1 s2r s1c
