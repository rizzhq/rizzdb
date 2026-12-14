# A transaction whose snapshot predates a concurrent DROP INDEX: reads planned on the dropped index fail with XX000 "not covered".
import sys; sys.path.insert(0,'.')
from srv import *
storage=sys.argv[1] if len(sys.argv)>1 else "row"
p=start(f"/tmp/audit-d2/dropidx-{storage}", storage)
c=connect(); d=connect()
def run(conn, s, *a):
    try:
        r=conn.execute(s,*a); out=r.fetchall() if r.description else r.statusmessage
        print(f"  {s} -> {out}")
    except Exception as e:
        print(f"  {s} -> ERR sqlstate={getattr(e,'sqlstate',None)} {type(e).__name__}: {e}")
run(c,"create table t(id int primary key, a int not null, s text not null)")
run(c,"insert into t select g, g%50, 'w'||(g%7) from generate_series(1,2000) g")
run(c,"create index ia on t using ordered (a)")
run(c,"create index ib on t using bitmap (s)")
run(c,"create index ifts on t using fulltext (s)")
run(c,"begin")
run(c,"select count(*) from t where a between 1 and 5")
run(d,"drop index ia"); run(d,"drop index ib"); run(d,"drop index ifts")
for q in ["select count(*) from t where a between 1 and 5","select id from t where a = 3 order by id limit 3","select max(a) from t where a < 10",
          "select count(*) from t where s='w3'","select s, count(*) from t group by s order by s limit 2","select count(*) from t where fts_match('w3')"]:
    run(c,q)
run(c,"rollback")
print("autocommit after drop:")
run(c,"select count(*) from t where a between 1 and 5")
stop(p)
