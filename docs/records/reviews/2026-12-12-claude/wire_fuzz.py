"""pgwire robustness: random/mutated protocol messages and resource-heavy statements.

Usage: python3 docs/reviews/2026-12-12-claude/wire_fuzz.py [fuzz|heavy|all] [--seed S] [--iters N]

fuzz:  random sequences of well-formed and corrupted frontend messages on many
       connections; the server process must stay up and keep serving a clean client.
heavy: statements that try to exceed --query-memory-limit-mb 64 / statement timeout 5 s;
       each must fail or finish cleanly with bounded RSS.
"""

from __future__ import annotations

import random
import socket
import struct
import sys
import time

import psycopg

from common import Rizz, run_sql


def msg(tag: bytes, body: bytes) -> bytes:
    return tag + struct.pack("!I", len(body) + 4) + body


def cstr(s: str) -> bytes:
    return s.encode() + b"\0"


SQLS = ["SELECT 1", "SELECT $1::int + $2", "SELECT * FROM f WHERE id = $1", "INSERT INTO f VALUES ($1, $2)",
        "BEGIN", "COMMIT", "ROLLBACK", "SAVEPOINT a", "ROLLBACK TO a", "", ";", "SELECT $1", "COPY f FROM STDIN",
        "SELECT id, t FROM f ORDER BY id", "UPDATE f SET t = $1 WHERE id = $2 RETURNING *", "DELETE FROM f",
        "SELECT repeat('x', 100000)", "CREATE TABLE IF NOT EXISTS g (a int)", "DROP TABLE IF EXISTS g", "SHOW ALL",
        "SELECT * FROM pg_catalog.pg_class", "DISCARD ALL", "DEALLOCATE ALL", "SET a = 1", "SELECT $32767", "\0"]


def rand_param(rnd: random.Random) -> bytes:
    k = rnd.randrange(8)
    if k == 0:
        return struct.pack("!i", -1)
    if k == 1:
        v = struct.pack("!i", rnd.randint(-5, 5))
    elif k == 2:
        v = str(rnd.randint(-10, 10)).encode()
    elif k == 3:
        v = bytes(rnd.randrange(256) for _ in range(rnd.randint(0, 20)))
    elif k == 4:
        v = struct.pack("!q", rnd.getrandbits(63))
    elif k == 5:
        v = struct.pack("!hhhh", rnd.randint(0, 5), rnd.randint(-3, 3), rnd.choice([0, 0x4000, 0xC000 - 65536]), rnd.randint(0, 9)) + b"\x00\x01" * rnd.randint(0, 5)
    elif k == 6:
        return struct.pack("!i", rnd.choice([1 << 30, -2, 0x7FFFFFFF]))
    else:
        v = b"x" * rnd.randint(0, 3)
    return struct.pack("!i", len(v)) + v


def rand_msg(rnd: random.Random) -> bytes:
    k = rnd.randrange(14)
    st, po = rnd.choice(["", "s1", "s2"]), rnd.choice(["", "p1", "p2"])
    if k == 0:
        return msg(b"Q", cstr(rnd.choice(SQLS)))
    if k in (1, 2):
        n = rnd.randint(0, 3)
        oids = b"".join(struct.pack("!I", rnd.choice([0, 23, 20, 25, 1700, 16, 17, 1082, 1114, 114, 3802, 99999])) for _ in range(n))
        return msg(b"P", cstr(st) + cstr(rnd.choice(SQLS)) + struct.pack("!h", n) + oids)
    if k in (3, 4):
        nf, np_, nr = rnd.randint(0, 3), rnd.randint(0, 3), rnd.randint(0, 3)
        body = cstr(po) + cstr(st) + struct.pack("!h", nf) + b"".join(struct.pack("!h", rnd.choice([0, 1, 2, -1])) for _ in range(nf))
        body += struct.pack("!h", np_ if rnd.random() < 0.9 else rnd.choice([-1, 30000])) + b"".join(rand_param(rnd) for _ in range(np_))
        body += struct.pack("!h", nr) + b"".join(struct.pack("!h", rnd.choice([0, 1, 7])) for _ in range(nr))
        return msg(b"B", body)
    if k == 5:
        return msg(b"E", cstr(po) + struct.pack("!i", rnd.choice([0, 1, 2, -1, 1 << 30])))
    if k == 6:
        return msg(b"D", rnd.choice([b"S", b"P", b"X"]) + cstr(rnd.choice([st, po])))
    if k == 7:
        return msg(b"C", rnd.choice([b"S", b"P", b"X"]) + cstr(rnd.choice([st, po])))
    if k in (8, 9):
        return msg(b"S", b"")
    if k == 10:
        return msg(b"H", b"")
    if k == 11:
        return msg(rnd.choice([b"d", b"c", b"f"]), bytes(rnd.randrange(256) for _ in range(rnd.randint(0, 30))))
    if k == 12:
        return msg(bytes([rnd.randrange(256)]), bytes(rnd.randrange(256) for _ in range(rnd.randint(0, 40))))
    raw = bytearray(rand_msg(rnd))
    for _ in range(rnd.randint(1, 3)):
        if len(raw) > 1:
            raw[rnd.randrange(len(raw))] = rnd.randrange(256)
    return bytes(raw)


def fuzz(seed: int, iters: int) -> bool:
    rnd = random.Random(seed)
    rz = Rizz()
    good = rz.connect()
    good.execute("CREATE TABLE f (id int PRIMARY KEY, t text)")
    good.execute("INSERT INTO f VALUES (1, 'a'), (2, 'b')")
    base = rz.rss_mb()
    for it in range(iters):
        try:
            s = socket.create_connection(("127.0.0.1", rz.port), timeout=2)
            body = struct.pack("!I", 196608) + b"user\0postgres\0database\0postgres\0\0"
            s.sendall(struct.pack("!I", len(body) + 4) + body)
            s.settimeout(0.01)
            for _ in range(rnd.randint(1, 40)):
                s.sendall(rand_msg(rnd))
                try:
                    while s.recv(65536):
                        pass
                except (TimeoutError, OSError):
                    pass
            s.close()
        except OSError:
            pass
        if not rz.alive():
            print(f"fuzz: SERVER DIED at iteration {it} (seed {seed}):", rz.log_tail(4).replace("\n", " / "))
            return False
    time.sleep(1)
    r = run_sql(good, "SELECT count(*) FROM pg_catalog.pg_class WHERE relname = 'f'")
    c2 = rz.connect()
    ok2 = run_sql(c2, "SELECT 1")
    log = rz.log_tail(400)
    panics = sum(1 for line in log.splitlines() if "panicked" in line)
    print(f"fuzz: seed={seed} iters={iters} alive={rz.alive()} old_conn={r[0]} new_conn={ok2[0]} "
          f"rss {base:.0f} -> {rz.rss_mb():.0f} MiB panics_logged={panics}")
    if panics:
        print("   first panic:", next(line for line in log.splitlines() if "panicked" in line)[:200])
    return rz.alive() and ok2[0] == "ok" and panics == 0


HEAVY = [
    "SELECT count(*) FROM generate_series(1, 100000000)",
    "SELECT a.x FROM generate_series(1, 3000000) a(x) ORDER BY a.x DESC LIMIT 1",
    "SELECT count(*) FROM h a, h b, h c",
    "SELECT a.id FROM h a, h b ORDER BY a.t, b.t LIMIT 1",
    "SELECT count(DISTINCT a.t || b.t) FROM h a, h b",
    "SELECT a.t || b.t AS k, count(*) FROM h a, h b GROUP BY 1 ORDER BY 2 DESC LIMIT 1",
    "SELECT length(string_agg(a.t || b.t, ',')) FROM h a, h b",
    "SELECT count(*) FROM h a JOIN h b ON a.v = b.v",
    "SELECT length(repeat(t, 1000000)) FROM h LIMIT 1",
    "SELECT length(lpad('x', 2000000000, 'y'))",
    "SELECT length(rpad(t, 1000000000)) FROM h LIMIT 1",
    "SELECT sum(length(replace(repeat('a', 1000000), 'a', repeat('b', 1000)))) FROM h",
    "SELECT length(concat(repeat('a', 1000000), repeat('b', 1000000))) FROM h a, h b LIMIT 1",
    "SELECT max(length(json_build_object('k', repeat(t, 100000))::text)) FROM h",
    "WITH a AS (SELECT a.t x FROM h a, h b) SELECT count(*) FROM a p JOIN a q ON p.x = q.x",
    "SELECT * FROM h a, h b",
    "INSERT INTO h2 SELECT a.id * 100000 + b.id, a.t || b.t FROM h a, h b",
    "UPDATE h SET t = repeat(t, 200000)",
    "SELECT id FROM h WHERE t IN (SELECT a.t || b.t FROM h a, h b)",
    "SELECT (SELECT count(*) FROM h b WHERE b.v <> a.v) FROM h a",
    "SELECT count(*) FROM h WHERE t LIKE '%a%b%c%d%e%f%g%h%i%j%k%l%m%n%'",
    "SELECT count(*) FROM h a, h b WHERE a.t LIKE '%' || b.t || '%'",
]


def heavy() -> bool:
    rz = Rizz("--query-memory-limit-mb", "64", "--statement-timeout-secs", "5")
    c = rz.connect()
    c.execute("CREATE TABLE h (id int PRIMARY KEY, v int, t text)")
    c.execute("CREATE TABLE h2 (id bigint PRIMARY KEY, t text)")
    for lo in range(0, 20000, 1000):
        c.execute("INSERT INTO h VALUES " + ", ".join(f"({i}, {i % 10}, 'row text value number {i}')" for i in range(lo, lo + 1000)))
    base, bad = rz.rss_mb(), []
    for q in HEAVY:
        peak = [rz.rss_mb()]
        import threading

        done = threading.Event()

        def sample() -> None:
            t_start = time.time()
            while not done.wait(0.05):
                if rz.alive():
                    peak[0] = max(peak[0], rz.rss_mb())
                if time.time() - t_start > 40:  # 8x the statement timeout: give up and restart
                    rz.kill9()

        th = threading.Thread(target=sample)
        th.start()
        t0 = time.time()
        try:
            cur = c.cursor()
            cur.execute(q)
            n = 0
            if cur.description:
                for _ in cur:
                    n += 1
                    if n > 2_000_000:
                        break
            res = f"ok rows={n}"
        except psycopg.Error as e:
            res = f"{e.sqlstate} {str(e).splitlines()[0][:50]}"
        except RuntimeError:
            res = "aborted by probe"
        dt = time.time() - t0
        done.set()
        th.join()
        flag = ""
        if dt > 12 or peak[0] - base > 400:
            flag = "  <== FAIL"
            bad.append(q)
        print(f"heavy: {dt:5.1f}s peak_rss={peak[0]:5.0f} MiB {res:60} {q[:70]}{flag}", flush=True)
        if not rz.alive():
            rz.start()
        if c.closed:
            c = rz.connect()
    print("heavy: failures:", bad or "none")
    return not bad


if __name__ == "__main__":
    which = sys.argv[1] if len(sys.argv) > 1 and not sys.argv[1].startswith("--") else "all"
    seed = int(sys.argv[sys.argv.index("--seed") + 1]) if "--seed" in sys.argv else 1
    iters = int(sys.argv[sys.argv.index("--iters") + 1]) if "--iters" in sys.argv else 120
    ok = True
    if which in ("fuzz", "all"):
        ok &= fuzz(seed, iters)
    if which in ("heavy", "all"):
        ok &= heavy()
    sys.exit(0 if ok else 1)
