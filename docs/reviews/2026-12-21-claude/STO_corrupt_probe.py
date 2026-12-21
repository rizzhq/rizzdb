#!/usr/bin/env python3
"""STO corruption probe: single-byte flips in immutable files must be detected, never served.

Usage: STO_corrupt_probe.py <server-binary> <work-dir> <port> [seed] [trials]
Builds a small database (row + column tables, ordered/bitmap/JSON-bitmap/fulltext indexes,
out-of-row blobs), CHECKPOINTs and COMPACTs it, stops the server, records baseline answers to a
query battery that reads every column and every index, then for each trial copies the directory,
XORs one byte of one .run/.seg/.blb/.tbl/.sys file, restarts the server and re-runs the battery.
Outcome classes: same (flip not observable), error (detected), nostart (detected at open),
WRONG (a query answered differently without an error = checksum gap), CRASH (server died).
"""
import os, random, shutil, subprocess, sys, time
import psycopg

BIN, WORK, PORT = sys.argv[1], sys.argv[2], int(sys.argv[3])
SEED = int(sys.argv[4]) if len(sys.argv) > 4 else 1
TRIALS = int(sys.argv[5]) if len(sys.argv) > 5 else 150
rng = random.Random(SEED)
BASE = os.path.join(WORK, "base")

def start(d):
    p = subprocess.Popen([BIN, "--data", d, "--listen", f"127.0.0.1:{PORT}", "--allow-maintenance"],
                         stdout=open(os.path.join(WORK, "server.log"), "a"), stderr=subprocess.STDOUT)
    for _ in range(100):
        if p.poll() is not None:
            return p, None
        try:
            return p, psycopg.connect(f"host=127.0.0.1 port={PORT} user=x dbname=x", autocommit=True)
        except Exception:
            time.sleep(0.05)
    return p, None

def stop(p):
    if p.poll() is None:
        p.terminate()
        try: p.wait(10)
        except Exception: p.kill(); p.wait()

QUERIES = [
    "SELECT id, i, d, n, t, b, dt, ts, j, u, cat, length(big), substr(big, 7000, 40), nb, ni FROM $T ORDER BY id",
    "SELECT count(*), sum(i), min(t), max(t), sum(length(big)), min(n), max(n), min(d), max(d) FROM $T",
    "SELECT id FROM $T WHERE i BETWEEN 100 AND 200 ORDER BY id",
    "SELECT id FROM $T WHERE i = 150 ORDER BY id",
    "SELECT id, t FROM $T WHERE t >= 'w5' AND t < 'w6' ORDER BY t, id",
    "SELECT id FROM $T WHERE cat = 3 AND nb ORDER BY id",
    "SELECT cat, nb, count(*) FROM $T GROUP BY 1, 2 ORDER BY 1, 2",
    "SELECT id FROM $T WHERE ni >= 10 AND ni < 100 AND cat = 1 ORDER BY id",
    "SELECT id FROM $T WHERE j->>'color' = 'red' ORDER BY id",
    "SELECT j->>'color', count(*) FROM $T GROUP BY 1 ORDER BY 1",
    "SELECT id FROM $T WHERE fts_match('w7') ORDER BY id",
    "SELECT id, bm25() FROM $T WHERE fts_match('common w3') ORDER BY bm25() DESC, id LIMIT 20",
    "SELECT id, t FROM $T WHERE id IN (1, 777, 1500, 2999, 3000)",
    "SELECT id, d FROM $T ORDER BY d DESC, id LIMIT 25",
    "SELECT id FROM $T WHERE n > 500 AND n < 600 ORDER BY id",
    "SELECT id FROM $T WHERE u = '00000007-0000-4000-8000-000000000007'",
]
TABLES = ["cr", "cc"]

def battery(conn):
    out = []
    for q in QUERIES:
        for t in TABLES:
            try:
                out.append(("ok", conn.execute(q.replace("$T", t)).fetchall()))
            except Exception as e:
                out.append(("err", str(e).splitlines()[0][:160]))
    return out

def build():
    os.makedirs(BASE)
    p, c = start(BASE)
    for t in TABLES:
        st = "row" if t == "cr" else "column"
        c.execute(f"""CREATE TABLE {t} (id BIGINT PRIMARY KEY, i BIGINT, d DOUBLE PRECISION, n NUMERIC(38,10),
            t TEXT, b BOOLEAN, dt DATE, ts TIMESTAMP, j JSONB, u UUID, cat INT NOT NULL, big TEXT,
            nb BOOLEAN NOT NULL, ni BIGINT NOT NULL) WITH (storage = '{st}')""")
        c.execute(f"CREATE INDEX {t}_i ON {t} USING ORDERED (i)")
        c.execute(f"CREATE INDEX {t}_t ON {t} USING ORDERED (t DESC, d)")
        c.execute(f"CREATE INDEX {t}_bm ON {t} USING BITMAP (cat, nb, ni BANDS (0, 10, 100))")
        c.execute(f"CREATE INDEX {t}_jb ON {t} USING BITMAP (j)")
        c.execute(f"CREATE INDEX {t}_ft ON {t} USING FULLTEXT (t, j)")
        for lo in range(1, 3001, 500):
            rows = []
            for g in range(lo, lo + 500):
                color = ("red", "green", "blue")[g % 3]
                big = "NULL" if g % 50 else "'" + ("blob%d" % g) * 2000 + "'"
                rows.append(f"({g}, {g % 400}, {g * 1.25}, {g}.{g % 1000:03d}3333333, 'w{g % 10} common tok{g}', "
                            f"{'true' if g % 3 == 0 else 'false'}, '20{10 + g % 20}-{1 + g % 12:02d}-{1 + g % 28:02d}', "
                            f"'2024-{1 + g % 12:02d}-{1 + g % 28:02d} {g % 24:02d}:{g % 60:02d}:00', "
                            f"'{{\"color\":\"{color}\",\"n\":{g}}}', '{g:08x}-0000-4000-8000-{g:012x}', "
                            f"{g % 6}, {big}, {'true' if g % 2 == 0 else 'false'}, {g % 150})")
            c.execute(f"INSERT INTO {t} VALUES " + ", ".join(rows))
            c.execute("CHECKPOINT")
        c.execute(f"UPDATE {t} SET i = i + 1 WHERE id % 7 = 0")
        c.execute(f"DELETE FROM {t} WHERE id % 31 = 0")
        c.execute("CHECKPOINT")
        c.execute(f"COMPACT {t}")
    c.execute("CHECKPOINT")
    base = battery(c)
    c.close(); stop(p)
    return base

if os.path.exists(WORK): shutil.rmtree(WORK)
os.makedirs(WORK)
base = build()
_p, _c = start(BASE)
print("baseline VERIFY:", str(_c.execute("VERIFY DATABASE").fetchall())[:300])
_c.close(); stop(_p)
errs = [b for b in base if b[0] == "err"]
print("baseline errors:", errs)
files = sorted(f for f in os.listdir(BASE) if f.rsplit(".", 1)[-1] in ("run", "seg", "blb", "tbl", "sys"))
print("files:", {e: sum(1 for f in files if f.endswith(e)) for e in ("run", "seg", "blb", "tbl", "sys")},
      "bytes:", sum(os.path.getsize(os.path.join(BASE, f)) for f in files))
tally = {}
for trial in range(TRIALS):
    d = os.path.join(WORK, "trial")
    if os.path.exists(d): shutil.rmtree(d)
    shutil.copytree(BASE, d)
    f = rng.choice(files)
    size = os.path.getsize(os.path.join(d, f))
    mode = rng.choice(["rand", "rand", "head", "tail"])
    off = {"rand": rng.randrange(size), "head": rng.randrange(min(size, 128)), "tail": size - 1 - rng.randrange(min(size, 128))}[mode]
    bit = 1 << rng.randrange(8)
    with open(os.path.join(d, f), "r+b") as fh:
        fh.seek(off); b = fh.read(1)[0]; fh.seek(off); fh.write(bytes([b ^ bit]))
    p, c = start(d)
    if c is None:
        cls = "nostart" if p.poll() is not None else "HANG-at-open"
        if p.poll() is not None and p.returncode not in (1, 2):
            cls = f"CRASH-at-open(rc={p.returncode})"
    else:
        try:
            got = battery(c)
            alive = p.poll() is None
            if not alive:
                cls = f"CRASH(rc={p.returncode})"
            elif got == base:
                try:
                    v = c.execute("VERIFY DATABASE").fetchall()
                    cls = "same+verify-detected" if v and v[0][0] != "OK" else "UNDETECTED(verify OK)"
                    if p.poll() is not None: cls = f"CRASH-in-verify(rc={p.returncode})"
                except Exception as e:
                    cls = "same+verify-error" if p.poll() is None else f"CRASH-in-verify(rc={p.returncode})"
            elif all(g == b or g[0] == "err" for g, b in zip(got, base)):
                cls = "error"
            else:
                cls = "WRONG"
                for qi, (g, b) in enumerate(zip(got, base)):
                    if g != b and g[0] != "err":
                        print(f"  WRONG RESULT trial={trial} file={f} off={off} bit={bit} size={size} query={QUERIES[qi // 2]} table={TABLES[qi % 2]} rows got={len(g[1])} want={len(b[1])}")
                        break
        except Exception as e:
            cls = "CRASH/conn-lost: " + str(e).splitlines()[0][:100] if p.poll() is not None else "error(conn): " + str(e)[:80]
        try: c.close()
        except Exception: pass
    stop(p)
    ext = f.rsplit(".", 1)[-1]
    tally[(ext, cls)] = tally.get((ext, cls), 0) + 1
    if cls not in ("same+verify-detected", "same+verify-error", "error", "nostart"):
        print(f"trial {trial}: file={f} size={size} off={off} bit={bit} -> {cls}", flush=True)
print("TALLY:")
for k in sorted(tally): print("  ", k, tally[k])
