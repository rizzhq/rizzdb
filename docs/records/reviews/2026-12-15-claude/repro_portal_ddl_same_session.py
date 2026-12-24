# Single-session variant: inside one transaction, a named portal is bound and described, then the
# same session ALTERs the table (simple Query), then Executes the portal.
import sys; sys.path.insert(0, sys.argv[0].rsplit('/',1)[0])
from wire import W
port=int(sys.argv[1]) if len(sys.argv)>1 else 55430
w=W(port)
for s in ["drop table if exists sc4", "create table sc4(id int primary key, v text, w text)", "insert into sc4 values (1, 'a', 'b')", "BEGIN"]:
    w.query(s); w.until_ready(False)
w.parse("s","select * from sc4"); w.bind("p","s",rfmts=(1,)); w.describe(b'P',"p"); w.sync(); w.until_ready()
for s in ["alter table sc4 drop column v", "alter table sc4 drop column w", "alter table sc4 add column v int", "update sc4 set v = 7"]:
    print("--", s); w.query(s); w.until_ready()
w.execute("p"); w.sync(); w.until_ready()
w.query("COMMIT"); w.until_ready()
