# Race: SELECT planned on an ordered index while another session DROPs it -> XX000 "table N not covered" (no fallback).
import sys, threading, time, random; sys.path.insert(0,'.')
from srv import *
import psycopg
storage=sys.argv[1] if len(sys.argv)>1 else "column"; dur=float(sys.argv[2]) if len(sys.argv)>2 else 60
p=start(f"/tmp/audit-d2/dropidx-race-{storage}", storage)
c=connect()
c.execute("create table t(id int primary key, a int not null)")
c.execute("insert into t select g, g%50 from generate_series(1,50000) g")
ev=threading.Event(); hits=[]; n=[0]
QS=["select count(*) from t where a between 10 and 30","select id from t where a = 7 order by id limit 3","select max(a) from t where a < 20","select sum(id) from t where a between 3 and 4"]
def reader(i):
    conn=connect(); r=random.Random(i)
    while not ev.is_set():
        q=r.choice(QS)
        try: conn.execute(q).fetchall(); n[0]+=1
        except psycopg.errors.InternalError_ as e: hits.append((q,e.sqlstate,str(e)))
def ddl():
    conn=connect()
    while not ev.is_set():
        conn.execute("create index ia on t using ordered (a)"); time.sleep(0.05); conn.execute("drop index ia")
ts=[threading.Thread(target=reader,args=(i,)) for i in range(3)]+[threading.Thread(target=ddl)]
for t in ts: t.start()
time.sleep(dur); ev.set()
for t in ts: t.join()
print(storage,"queries",n[0],"XX000 failures",len(hits))
for h in hits[:6]: print("  ",h)
stop(p)
