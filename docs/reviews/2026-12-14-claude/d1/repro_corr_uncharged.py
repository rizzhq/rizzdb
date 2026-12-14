"""P0 reproducer: a correlated subquery's projected output rows are built uncharged by the
row-level executor (bound_exec.rs `body`), so --query-memory-limit-mb 64 does not stop the
statement from growing the process to gigabytes; under an address-space cap the server aborts.

Usage: python3 repro_corr_uncharged.py [repeat_factor] [as_limit_bytes] [in|group]
`group` exercises the uncharged GROUP BY table of `aggregate` (zero output rows).
Needs /tmp/audit-d1/base (setup.py: t(id int pk, g int, s text), 200k rows)."""
import harness as h, shutil, sys
rep = int(sys.argv[1]) if len(sys.argv) > 1 else 500
as_limit = int(sys.argv[2]) if len(sys.argv) > 2 else 6000000000
shutil.rmtree("/tmp/audit-d1/db", ignore_errors=True); shutil.copytree("/tmp/audit-d1/base", "/tmp/audit-d1/db")
p = h.start(timeout=60, mem=64, fresh=False, as_limit=as_limit)
print("baseline RSS MB", h.rss_kb(p.pid) // 1024)
mode = sys.argv[3] if len(sys.argv) > 3 else "in"
sql = {"in": f"select a.id from t a where a.id < 3 and 'zz' in (select repeat(b.s, {rep}) from t b where b.g <> a.g)",
       "group": f"select a.id from t a where a.id < 3 and exists (select 1 from t b where b.g <> a.g group by repeat(b.s, {rep}) having count(*) > 5)"}[mode]
h.run(p, sql, label=f"{mode} repeat {rep}")
if p.poll() is not None:
    print("SERVER PROCESS EXITED, code", p.returncode)
    print("\n".join(open("/tmp/audit-d1/db.log").read().strip().splitlines()[-3:]))
else:
    p.kill()
