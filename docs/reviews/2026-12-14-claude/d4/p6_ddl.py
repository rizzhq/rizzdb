"""Prepared statement described, then table altered, then executed: result shape changes silently."""
from pgw import *
c = Conn()
def run(label, data):
    c.send(data); print(label)
    for m in pretty(c.until_ready()): print("   ", m)
run("setup", Q("DROP TABLE IF EXISTS dd; CREATE TABLE dd (id INT PRIMARY KEY, x TEXT); INSERT INTO dd VALUES (1, '12345678')"))
run("prepare+describe", P("s", "SELECT * FROM dd") + D(b"S", "s") + S)
run("alter", Q("ALTER TABLE dd DROP COLUMN x; ALTER TABLE dd ADD COLUMN x BIGINT; UPDATE dd SET x = 7"))
run("execute old stmt binary", B("p", "s", rfmts=[1]) + E("p") + S)
run("alter add", Q("ALTER TABLE dd ADD COLUMN y TEXT"))
run("execute old stmt", B("p", "s") + E("p") + S)
