# Adapted from PostgreSQL pg_isolation: refs/postgres/src/test/isolation/specs/fk-concurrent-pk-upd.spec
# Tests concurrent parent UNIQUE-key update vs child INSERT / parent DELETE under Snapshot Isolation.
#
# @skip[non-goal:immutable-primary-key]: UPDATE mutating PRIMARY KEY column (ADR-0005; exercises UNIQUE parent key)
# @skip[non-goal:read-committed-row-locks]: PG READ COMMITTED pessimistic FOR KEY SHARE blocking (ADR-0005 optimistic SI)

setup
{
  CREATE TABLE iso_fk_p (id BIGINT PRIMARY KEY, code BIGINT UNIQUE);
  CREATE TABLE iso_fk_c (id BIGINT PRIMARY KEY, pcode BIGINT REFERENCES iso_fk_p(code) ON DELETE RESTRICT ON UPDATE RESTRICT);
  INSERT INTO iso_fk_p VALUES (1, 10), (2, 20);
}

teardown
{
  DROP TABLE IF EXISTS iso_fk_c;
  DROP TABLE IF EXISTS iso_fk_p;
}

session s1
step s1b      { BEGIN ISOLATION LEVEL REPEATABLE READ; }
step s1snap   { SELECT id, code FROM iso_fk_p ORDER BY id; }
step s1upd    { UPDATE iso_fk_p SET code = 11 WHERE id = 1; }
step s1upd2   { UPDATE iso_fk_p SET code = 22 WHERE id = 2; }
step s1del1   { DELETE FROM iso_fk_p WHERE id = 1; }
step s1c      { COMMIT; }
step s1r      { ROLLBACK; }

session s2
step s2b      { BEGIN ISOLATION LEVEL REPEATABLE READ; }
step s2snap   { SELECT id, code FROM iso_fk_p ORDER BY id; }
step s2ins1   { INSERT INTO iso_fk_c VALUES (100, 10); }
step s2c      { COMMIT; }

# Concurrent parent key update commits first -> child insert referencing old key must conflict (40001)
# @expect s2c=ERR:40001
# @verify SELECT id, code FROM iso_fk_p ORDER BY id == [[1, 11], [2, 20]]
# @verify SELECT id, pcode FROM iso_fk_c ORDER BY id == []
permutation s1b s2b s1snap s2snap s1upd s2ins1 s1c s2c

# Concurrent child insert commits first -> parent key update must conflict (40001)
# @expect s1c=ERR:40001
# @verify SELECT id, code FROM iso_fk_p ORDER BY id == [[1, 10], [2, 20]]
# @verify SELECT id, pcode FROM iso_fk_c ORDER BY id == [[100, 10]]
permutation s1b s2b s1snap s2snap s1upd s2ins1 s2c s1c

# Parent update rolls back -> child insert commits cleanly
# @verify SELECT id, code FROM iso_fk_p ORDER BY id == [[1, 10], [2, 20]]
# @verify SELECT id, pcode FROM iso_fk_c ORDER BY id == [[100, 10]]
permutation s1b s2b s1snap s2snap s1upd s2ins1 s1r s2c

# Unrelated parent row update + child insert on row 1 both commit cleanly
# @pg_compare
# @verify SELECT id, code FROM iso_fk_p ORDER BY id == [[1, 10], [2, 22]]
# @verify SELECT id, pcode FROM iso_fk_c ORDER BY id == [[100, 10]]
permutation s1b s2b s1snap s2snap s1upd2 s2ins1 s1c s2c

# Concurrent parent DELETE commits first -> child INSERT must conflict (40001)
# @expect s2c=ERR:40001
# @verify SELECT id, code FROM iso_fk_p ORDER BY id == [[2, 20]]
# @verify SELECT id, pcode FROM iso_fk_c ORDER BY id == []
permutation s1b s2b s1snap s2snap s1del1 s2ins1 s1c s2c
