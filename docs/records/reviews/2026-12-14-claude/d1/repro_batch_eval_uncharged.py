"""P0 reproducer: vec_agg::Fold::columnar evaluates aggregate argument expressions for a whole
input batch (eval_column) without charging the pool. With a 1024-row scan batch and values up
to the 16 MiB string cap, one batch can allocate ~16 GiB regardless of --query-memory-limit-mb.
With a table-function / virtual input (generate_series) the "batch" is the whole input.

Usage: python3 repro_batch_eval_uncharged.py [table|gs] [as_limit_bytes]
`table` needs /tmp/audit-d1/base (setup.py); `gs` needs no data."""
import harness as h, shutil, sys
mode = sys.argv[1] if len(sys.argv) > 1 else "table"
as_limit = int(sys.argv[2]) if len(sys.argv) > 2 else 2500000000
if mode == "table":
    shutil.rmtree("/tmp/audit-d1/db", ignore_errors=True); shutil.copytree("/tmp/audit-d1/base", "/tmp/audit-d1/db")
    p = h.start(timeout=60, mem=64, fresh=False, as_limit=as_limit)
    big = " || ".join(["repeat('x', 1000000)"] * 8)   # 8 MB per row (REPEAT alone caps at 1 MiB)
    sql = f"select count({big}) from t"
else:
    p = h.start(timeout=60, mem=64, as_limit=as_limit)
    sql = "select count(repeat('x', 10000)) from generate_series(1, 200000) g"
print("pool 64 MB, address-space cap", as_limit // 10**6, "MB")
h.run(p, sql, label=sql)
if p.poll() is not None:
    print("SERVER PROCESS EXITED, code", p.returncode)
    print("\n".join(open("/tmp/audit-d1/db.log").read().strip().splitlines()[-3:]))
else:
    p.kill()
