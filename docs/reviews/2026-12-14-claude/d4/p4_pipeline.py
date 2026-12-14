from pgw import *
c = Conn()
def run(label, data):
    c.send(data)
    print(label)
    for m in pretty(c.until_ready()): print("   ", m)
run("setup", Q("DROP TABLE IF EXISTS pl; CREATE TABLE pl (id INT PRIMARY KEY, v TEXT)"))
# 1. implicit txn: insert ok, then error, then Sync => insert must be rolled back
run("implicit txn error mid-pipeline", P("", "INSERT INTO pl VALUES (1, 'a')") + B("", "") + E("") + P("", "SELECT 1/0") + B("", "") + E("") + S)
run("check", Q("SELECT * FROM pl"))
# 2. two inserts, second dup PK
run("dup", P("", "INSERT INTO pl VALUES ($1, 'a')") + B("", "", ["5"]) + E("") + B("", "", ["5"]) + E("") + S)
run("check", Q("SELECT * FROM pl"))
# 3. Execute completed portal twice
run("exec twice", P("s1", "SELECT id FROM pl") + B("p1", "s1") + E("p1") + E("p1") + S)
run("exec twice rowlimit", B("p1", "s1") + E("p1", 1) + E("p1", 1) + E("p1", 1) + S)
# 4. too many params
run("extra params", P("", "SELECT $1::int") + B("", "", ["1", "2", "3"]) + E("") + S)
run("missing params", P("", "SELECT $1::int, $2::int") + B("", "", ["1"]) + E("") + S)
# 5. explicit txn with error -> E status, then rollback
run("explicit", Q("BEGIN") )
run("err in txn", P("", "SELECT 1/0") + B("", "") + E("") + S)
run("rollback ext", P("", "ROLLBACK") + B("", "") + E("") + S)
# 6. BEGIN inside extended pipeline then insert then sync
run("begin ext", P("", "BEGIN") + B("", "") + E("") + P("", "INSERT INTO pl VALUES (7,'x')") + B("", "") + E("") + S)
run("commit ext", P("", "COMMIT") + B("", "") + E("") + S)
run("check", Q("SELECT * FROM pl ORDER BY id"))
# 7. Portals survive across Sync in explicit txn; named portal row limit across sync
run("begin", Q("BEGIN"))
run("portal partial", P("s2", "SELECT id FROM pl ORDER BY id") + B("cur", "s2") + E("cur", 1) + S)
run("portal resume", E("cur", 1) + S)
run("commit", Q("COMMIT"))
# 8. Close nonexistent; Describe nonexistent
run("close missing", C(b"S", "nope") + C(b"P", "nope") + S)
run("describe missing", D(b"S", "nope") + S)
# 9. Unnamed statement reused after Simple query?
run("unnamed after Q", P("", "SELECT 42") + S)
run("Q", Q("SELECT 1"))
run("bind unnamed after Q", B("", "") + E("") + S)
