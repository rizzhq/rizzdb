"""P0 repro: archive-then-TRUNCATE in one transaction silently loses a row that another
session inserted and committed (acknowledged) while the archiving transaction was open.
The row ends up neither in the archive nor in the source table. PostgreSQL blocks the
insert until the TRUNCATE commits, so the row survives there; with DELETE instead of
TRUNCATE rizzdb (Snapshot Isolation) also keeps it.
usage: python3 truncate_lost.py <port> [pg]   (pass any 2nd arg for a trust-auth PostgreSQL)"""
import psycopg, sys, threading
port=sys.argv[1]; pg=len(sys.argv)>2
DSN=("host=127.0.0.1 port=%s user=u dbname=postgres" if pg else "host=127.0.0.1 port=%s user=u password=p dbname=postgres")%port
def run(purge):
    A=psycopg.connect(DSN,autocommit=True)
    for s in ["drop table if exists tl","drop table if exists tl_archive","create table tl(id int primary key, v text)",
              "create table tl_archive(id int primary key, v text)","insert into tl values (1,'old')"]: A.execute(s)
    T=psycopg.connect(DSN,autocommit=True)
    T.execute("begin")
    T.execute("insert into tl_archive select * from tl")
    T.execute(purge)
    res={}
    def ins():
        B=psycopg.connect(DSN,autocommit=True)
        try: B.execute("insert into tl values (2,'new order')"); res['insert']="acknowledged"
        except Exception as e: res['insert']="ERR "+str(e)[:80]
    th=threading.Thread(target=ins); th.start(); th.join(timeout=2)
    before=res.get('insert','(blocked)')
    try: T.execute("commit"); c="committed"
    except Exception as e: c="ERR "+str(e)[:80]
    th.join()
    print("%-18s other-session insert: %-12s(final: %s)  archive txn: %s" % (purge, before, res.get('insert'), c))
    print("   tl:", A.execute("select * from tl order by id").fetchall(), " tl_archive:", A.execute("select * from tl_archive order by id").fetchall())
run("truncate tl")
run("delete from tl")
