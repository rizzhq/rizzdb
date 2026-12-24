"""Storage fault probes: disk full (tmpfs) and single-byte file corruption.

Usage: python3 docs/reviews/2026-12-12-claude/storage_faults.py [enospc|bitflip|all] [--storage row|column]

enospc:  fill a small tmpfs until writes fail; every acknowledged row must survive a
         restart once space is freed, and the server must not acknowledge writes it loses.
bitflip: for each file in a checkpointed data directory flip one byte in a copy and open
         it; the server must refuse to start or return an error -- never different data.
Needs root for the tmpfs mount (enospc only).
"""

from __future__ import annotations

import hashlib
import os
import random
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

import psycopg

from common import Rizz

STORAGE = sys.argv[sys.argv.index("--storage") + 1] if "--storage" in sys.argv else "row"


def enospc() -> bool:
    mnt = Path(tempfile.mkdtemp(prefix="rizz-review-enospc-"))
    subprocess.run(["mount", "-t", "tmpfs", "-o", "size=48m", "tmpfs", str(mnt)], check=True)
    ok = True
    try:
        (mnt / "filler").write_bytes(b"\0" * (16 << 20))
        data = mnt / "data"
        data.mkdir()
        rz = Rizz("--allow-maintenance", data_dir=data)
        c = rz.connect()
        c.execute(f"CREATE TABLE big (id int PRIMARY KEY, pad text NOT NULL) WITH (storage = '{STORAGE}')")
        c.execute("CREATE INDEX big_fts ON big USING FULLTEXT (pad)")
        acked, first_err, after_err_acks = [], None, []
        rnd = random.Random(1)
        for i in range(40000):
            pad = "".join(rnd.choice("abcdefghij ") for _ in range(3000)) + f" marker{i}"
            try:
                c.execute("INSERT INTO big VALUES (%s, %s)", (i, pad))
                (after_err_acks if first_err else acked).append(i)
            except psycopg.Error as e:
                if first_err is None:
                    first_err = f"{e.sqlstate} {str(e).splitlines()[0][:90]}"
                    first_at = i
                if c.closed or not rz.alive():
                    break
                if i > first_at + 30:
                    break
        alive = rz.alive()
        read_ok = None
        if alive:
            try:
                read_ok = rz.connect().execute("SELECT count(*) FROM big").fetchone()[0]
            except psycopg.Error as e:
                read_ok = f"error {e.sqlstate}"
        print(f"enospc[{STORAGE}]: acked={len(acked)} first_error={first_err!r} acked_after_first_error={len(after_err_acks)} "
              f"server_alive={alive} count_while_full={read_ok}")
        rz.kill9()
        (mnt / "filler").unlink()
        try:
            rz.start()
        except RuntimeError:
            print("   FAIL: server does not restart after space was freed:", rz.log_tail(4).replace("\n", " / "))
            return False
        c = rz.connect()
        ids = {r[0] for r in c.execute("SELECT id FROM big").fetchall()}
        lost = [i for i in acked + after_err_acks if i not in ids]
        extra = sorted(ids - set(acked) - set(after_err_acks))
        fts = c.execute("SELECT count(*) FROM big WHERE fts_match('marker5')").fetchone()[0]
        try:
            c.execute("INSERT INTO big VALUES (-1, 'after restart')")
            writable = True
        except psycopg.Error as e:
            writable = f"error {e.sqlstate} {str(e).splitlines()[0][:60]}"
        print(f"   after freeing 16 MiB + restart: rows={len(ids)} lost_acked={lost[:5]} unacked_present={len(extra)} "
              f"fts_marker5={fts} writable={writable}")
        ok = not lost and fts == (1 if 5 in ids else 0) and writable is True
        rz.kill9()
    finally:
        subprocess.run(["umount", "-l", str(mnt)], check=False)
        shutil.rmtree(mnt, ignore_errors=True)
    return ok


QUERIES = [
    "SELECT count(*), sum(v), min(id), max(id) FROM k",
    "SELECT id, v, s, d FROM k ORDER BY id",
    "SELECT id FROM k WHERE v BETWEEN 100 AND 200 ORDER BY v, id",
    "SELECT count(*) FROM k WHERE fts_match('word7')",
    "SELECT c, count(*) FROM k GROUP BY c ORDER BY c",
    "SELECT id FROM k WHERE c = 3 ORDER BY id",
]


def digest(rz: Rizz):
    c = rz.connect()
    h = hashlib.sha256()
    for q in QUERIES:
        h.update(repr(c.execute(q).fetchall()).encode())
    return h.hexdigest()


def bitflip() -> bool:
    base = Path(tempfile.mkdtemp(prefix="rizz-review-flip-"))
    silent = []
    try:
        src = base / "src"
        src.mkdir()
        rz = Rizz("--allow-maintenance", data_dir=src)
        c = rz.connect()
        c.execute(f"CREATE TABLE k (id int PRIMARY KEY, v int, s text, d numeric(10,2), c int NOT NULL) WITH (storage = '{STORAGE}')")
        c.execute("CREATE INDEX k_v ON k USING ORDERED (v ASC)")
        c.execute("CREATE INDEX k_c ON k USING BITMAP (c)")
        c.execute("CREATE INDEX k_fts ON k USING FULLTEXT (s)")
        rnd = random.Random(7)
        for lo in range(0, 6000, 500):
            vals = ", ".join(f"({i}, {rnd.randint(0, 999)}, 'text word{i % 13} item{i}', {i}.25, {i % 5})" for i in range(lo, lo + 500))
            c.execute(f"INSERT INTO k VALUES {vals}")
        c.execute("CHECKPOINT")
        for i in range(6000, 6200):  # leave a WAL tail after the checkpoint
            c.execute(f"INSERT INTO k VALUES ({i}, {i % 999}, 'tail word{i % 13}', 1.00, {i % 5})")
        want = digest(rz)
        c.close()
        rz.kill9()
        files = sorted(p for p in src.rglob("*") if p.is_file() and p.stat().st_size > 0)
        print(f"bitflip[{STORAGE}]: {len(files)} files: " + ", ".join(sorted({p.suffix or p.name for p in files})))
        tally: dict[str, int] = {}
        per_kind: dict[str, int] = {}
        for f in files:
            kind = f.suffix or f.name
            per_kind[kind] = per_kind.get(kind, 0) + 1
            if per_kind[kind] > 3:  # three files of each kind keep the run under a few minutes
                continue
            for frac in (0.02, 0.5, 0.97):
                work = base / "work"
                shutil.rmtree(work, ignore_errors=True)
                shutil.copytree(src, work)
                target = work / f.relative_to(src)
                b = bytearray(target.read_bytes())
                pos = min(len(b) - 1, int(len(b) * frac))
                b[pos] ^= 0x40
                target.write_bytes(b)
                try:
                    r2 = Rizz("--allow-maintenance", data_dir=work)
                except RuntimeError:
                    outcome = "refused to start"
                else:
                    try:
                        got = digest(r2)
                        outcome = "identical results" if got == want else "DIFFERENT RESULTS"
                    except psycopg.Error as e:
                        outcome = "query error" if r2.alive() else "PROCESS DIED on query"
                        del e
                    r2.kill9()
                kind = f.suffix or f.name
                tally[f"{kind}: {outcome}"] = tally.get(f"{kind}: {outcome}", 0) + 1
                if outcome in ("DIFFERENT RESULTS", "PROCESS DIED on query"):
                    silent.append((str(f.relative_to(src)), pos, outcome))
        for k, v in sorted(tally.items()):
            print(f"   {v:3d}  {k}")
        print("   silent/fatal:", silent[:8] or "none")
    finally:
        shutil.rmtree(base, ignore_errors=True)
    return not silent


if __name__ == "__main__":
    which = sys.argv[1] if len(sys.argv) > 1 and not sys.argv[1].startswith("--") else "all"
    res = {}
    if which in ("enospc", "all"):
        res["enospc"] = enospc()
    if which in ("bitflip", "all"):
        res["bitflip"] = bitflip()
    print("RESULT:", res)
    sys.exit(0 if all(res.values()) else 1)
