"""Bisect nesting depth of derived tables that overflows the connection thread stack."""
import harness as h, sys
def nested_derived(n):
    q = "select id from a"
    for _ in range(n): q = f"select id from ({q}) x"
    return q
def run(n, q=None):
    p = h.start(data="/tmp/audit-d1/derived", timeout=5, mem=64)
    c = h.connect()
    c.execute("create table a (id int primary key)"); c.execute("insert into a values (1)")
    _, _, res, alive = h.run(p, q or nested_derived(n), label=f"depth {n}")
    p.kill(); p.wait()
    return alive
for n in map(int, sys.argv[1:]): run(n)
