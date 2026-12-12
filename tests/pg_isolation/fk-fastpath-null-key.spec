# Adapted from PostgreSQL pg_isolation: refs/postgres/src/test/isolation/specs/fk-fastpath-null-key.spec
# Tests concurrent parent UPDATE setting a nullable UNIQUE referenced key to NULL vs child INSERT
# (both single-row and multi-row child batches).
#
# @skip[non-goal:read-committed-row-locks]: PG READ COMMITTED tuple-lock waiting on parent UPDATE (ADR-0005 optimistic SI)

setup
{
  CREATE TABLE iso_fkn_p (id BIGINT PRIMARY KEY, u BIGINT UNIQUE, c BIGINT);
  CREATE TABLE iso_fkn_c (id BIGINT PRIMARY KEY, a BIGINT REFERENCES iso_fkn_p(u));
  INSERT INTO iso_fkn_p VALUES (1, 5, 1), (2, 6, 2);
}

teardown
{
  DROP TABLE IF EXISTS iso_fkn_c;
  DROP TABLE IF EXISTS iso_fkn_p;
}

session s1
step s1b        { BEGIN ISOLATION LEVEL REPEATABLE READ; }
step s1snap     { SELECT id, u FROM iso_fkn_p ORDER BY id; }
step s1upd_null { UPDATE iso_fkn_p SET u = NULL WHERE id = 1; }
step s1c        { COMMIT; }

session s2
step s2b        { BEGIN ISOLATION LEVEL REPEATABLE READ; }
step s2snap     { SELECT id, u FROM iso_fkn_p ORDER BY id; }
step s2ins      { INSERT INTO iso_fkn_c VALUES (1, 5); }
step s2ins_arr  { INSERT INTO iso_fkn_c VALUES (1, 5), (2, 6); }
step s2c        { COMMIT; }

# Single-row child INSERT vs concurrent parent SET u = NULL (parent commits first -> child conflicts with 40001)
# @expect s2c=ERR:40001
# @verify SELECT id, u FROM iso_fkn_p ORDER BY id == [[1, null], [2, 6]]
# @verify SELECT id, a FROM iso_fkn_c ORDER BY id == []
permutation s1b s2b s1snap s2snap s1upd_null s2ins s1c s2c

# Multi-row child INSERT vs concurrent parent SET u = NULL (parent commits first -> child conflicts with 40001, 0 rows committed)
# @expect s2c=ERR:40001
# @verify SELECT id, u FROM iso_fkn_p ORDER BY id == [[1, null], [2, 6]]
# @verify SELECT id, a FROM iso_fkn_c ORDER BY id == []
permutation s1b s2b s1snap s2snap s1upd_null s2ins_arr s1c s2c

# Child commits first -> parent SET u = NULL must conflict with 40001 (no orphan child)
# @expect s1c=ERR:40001
# @verify SELECT id, u FROM iso_fkn_p ORDER BY id == [[1, 5], [2, 6]]
# @verify SELECT id, a FROM iso_fkn_c ORDER BY id == [[1, 5], [2, 6]]
permutation s1b s2b s1snap s2snap s1upd_null s2ins_arr s2c s1c

# After parent commits SET u = NULL, a fresh child transaction inserting 5 gets 23503 (PG 16 RR parity)
# @pg_compare
# @expect s2ins=ERR:23503
# @verify SELECT id, u FROM iso_fkn_p ORDER BY id == [[1, null], [2, 6]]
# @verify SELECT id, a FROM iso_fkn_c ORDER BY id == []
permutation s1b s1upd_null s1c s2b s2ins s2c
