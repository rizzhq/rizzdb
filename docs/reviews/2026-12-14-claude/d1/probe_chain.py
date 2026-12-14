"""Left-deep operator chains vs. binder/executor stack (each case on a fresh server if it dies)."""
import harness as h, sys
cases = {
 "concat": lambda n: "select " + " || ".join(["'x'"] * n),
 "concat_col": lambda n: "select " + " || ".join(["s"] * n) + " from a",
 "plus": lambda n: "select " + " + ".join(["1"] * n),
 "plus_col": lambda n: "select " + " + ".join(["id"] * n) + " from a",
 "minus": lambda n: "select " + " - ".join(["1"] * n),
 "mul": lambda n: "select " + " * ".join(["1"] * n),
 "jsonarrow": lambda n: "select '{}'::jsonb" + " -> 'a'" * n,
 "jsonarrow_text": lambda n: "select '{}'::jsonb" + " ->> 'a'" * (1) + "",
 "bitand": lambda n: "select " + " & ".join(["1"] * n),
 "mod": lambda n: "select " + " % ".join(["7"] * n),
 "cast_chain": lambda n: "select 1" + "::int" * n,
 "isnull": lambda n: "select 1" + " is not null" * n,
 "collate": lambda n: "select 'a'" + " collate \"C\"" * n,
 "between": lambda n: "select 1" + " = 1" * n,
 "like": lambda n: "select 'a'" + " like 'a'" * n,
 "dot_neg": lambda n: "select " + "-" * n + "1",
}
p = None
def ensure():
    global p
    if p is None or p.poll() is not None:
        p = h.start(data="/tmp/audit-d1/chain", timeout=5, mem=64)
        c = h.connect(); c.execute("create table a (id int primary key, s text)"); c.execute("insert into a values (1,'x')")
for name in (sys.argv[1:] or cases):
    for n in (100, 150, 180, 200, 255):
        ensure()
        _, _, res, alive = h.run(p, cases[name](n), label=f"{name}({n})")
        if not alive or res.startswith("ERR"):
            if not alive: print("   ^^^ SERVER CRASHED:", open("/tmp/audit-d1/chain.log").read().strip().splitlines()[-2])
            break
if p: p.kill()
