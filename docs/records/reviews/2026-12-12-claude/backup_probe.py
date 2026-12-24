"""Online BACKUP under concurrent transfers, DDL churn and compaction, then open the backup.

Usage: python3 docs/reviews/2026-12-12-claude/backup_probe.py [--storage row|column] [--backups N]

The backup directory is opened by a second rizzdb-server and must be a consistent
snapshot: money conserved, balances equal the ledger's net effect, every transfer
acknowledged before BACKUP was issued present, index paths agreeing with scans.
"""

from __future__ import annotations

import argparse
import shutil
import sys
import tempfile
import threading
import time
from pathlib import Path

import psycopg

import crash_bank as cb
from common import Rizz


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--storage", default="row")
    ap.add_argument("--backups", type=int, default=4)
    a = ap.parse_args()
    root = Path(tempfile.mkdtemp(prefix="rizz-review-backup-"))
    problems: list[str] = []
    try:
        rz = Rizz("--allow-maintenance", "--backup-root", str(root))
        cb.setup(rz, a.storage)
        st = cb.State()
        ths = [threading.Thread(target=cb.worker, args=(rz, st, i)) for i in range(6)]
        ths.append(threading.Thread(target=cb.churn, args=(rz, st, 0)))
        for t in ths:
            t.start()
        admin = rz.connect()
        for n in range(a.backups):
            time.sleep(1.0)
            with st.lock:
                before = dict(st.acked)
            t0 = time.time()
            try:
                admin.execute(f"BACKUP TO 'b{n}'")
            except psycopg.Error as e:
                problems.append(f"backup {n}: BACKUP failed: {str(e).splitlines()[0]}")
                continue
            took = time.time() - t0
            with st.lock:
                after = dict(st.acked)
                failed = set(st.failed)
            try:
                rb = Rizz(data_dir=root / f"b{n}")
            except RuntimeError:
                problems.append(f"backup {n}: backup directory does not open")
                continue
            snap = cb.State()
            c = rb.connect()
            present = {r[0]: (r[1], r[2], r[3]) for r in c.execute("SELECT id, src, dst, amount FROM ledger").fetchall()}
            for lid, t in before.items():
                if present.get(lid) != t:
                    problems.append(f"backup {n}: transfer {lid} acked before BACKUP is missing")
            for lid in present:
                if lid in failed:
                    problems.append(f"backup {n}: rolled-back transfer {lid} present")
            # verify internal consistency treating exactly the present rows as committed
            snap.acked = present
            before_n = len(problems)
            cb.verify(rb, snap, problems, f"backup {n}")
            print(f"backup {n}: took {took:.2f}s, acked before={len(before)} after={len(after)} "
                  f"in backup={len(present)} new problems={len(problems) - before_n}", flush=True)
            c.close()
            rb.destroy()
        st.stop = True
        for t in ths:
            t.join()
    finally:
        shutil.rmtree(root, ignore_errors=True)
    for p in problems[:30]:
        print("PROBLEM:", p)
    print("RESULT:", "FAIL" if problems else "PASS", f"storage={a.storage}")
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
