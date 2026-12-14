"""Reproducer: a join inside a correlated subquery whose ON reads the outer row runs in
bound_exec.rs `join_under_outer`, which builds the whole joined product (cloned rows) without
charging the pool; it is charged only after the join completes.

Usage: python3 repro_join_under_outer.py [rows] [as_limit_bytes] [timeout_s]"""
import harness as h, sys
n = int(sys.argv[1]) if len(sys.argv) > 1 else 3000
as_limit = int(sys.argv[2]) if len(sys.argv) > 2 else 2500000000
timeout = int(sys.argv[3]) if len(sys.argv) > 3 else 60
p = h.start(data="/tmp/audit-d1/juo", timeout=timeout, mem=64, as_limit=as_limit)
c = h.connect()
c.execute("create table f (id int primary key, g int, s text)")
c.execute(f"insert into f select i, 1, repeat('x', 1000) from generate_series(1, {n}) i")
print("pool 64 MB, AS cap", as_limit // 10**6, "MB, rows", n)
sql = "select a.id from f a where a.id = 1 and exists (select 1 from f b join f c on c.g = b.g and a.id > 0)"
h.run(p, sql, label=sql)
if p.poll() is not None:
    print("SERVER PROCESS EXITED, code", p.returncode)
    print("\n".join(open("/tmp/audit-d1/juo.log").read().strip().splitlines()[-3:]))
else:
    p.kill()
