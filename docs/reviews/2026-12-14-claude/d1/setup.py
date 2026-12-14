import harness as h, sys
p = h.start(timeout=60, mem=64)
c = h.connect()
c.execute("create table t (id int primary key, g int, s text)")
h.run(p, "insert into t select i, i % 1000, 'x' || i from generate_series(1, 200000) as i", conn=c)
h.run(p, "select count(*) from t", conn=c)
p.terminate(); p.wait()
