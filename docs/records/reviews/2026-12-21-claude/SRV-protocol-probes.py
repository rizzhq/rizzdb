#!/usr/bin/env python3
"""Small pgwire divergence probes (raw sockets) against a throwaway rizzdb-server.

Usage: SRV-protocol-probes.py <server-binary> <workdir> [--port 55532]

 1 invalid UTF-8 in a Simple Query literal is stored as U+FFFD instead of being rejected (PG: 22021)
 2 NUL byte inside a bound text parameter is accepted (PG: 22021)
 3 a ';' after \\' inside E'...' splits the simple-query statement
 4 dollar-quoted strings
 5 CopyData / CopyDone / CopyFail outside COPY: ErrorResponse + extra ReadyForQuery (PG: ignored)
 6 unsupported message type inside an extended-query pipeline: spurious ReadyForQuery, pipeline goes on
 7 SET statement_timeout / startup options are not honoured
 8 more than 32767 bind parameters
 9 connection setup latency (accept loop polls every 10 ms)
"""
import argparse, os, shutil, socket, statistics, struct, subprocess, time

def startup(params):
    body = struct.pack("!i", 196608)
    for k, v in params.items():
        body += k.encode() + b"\0" + v.encode() + b"\0"
    body += b"\0"
    return struct.pack("!i", len(body) + 4) + body
def msg(tag, body=b""): return tag + struct.pack("!i", len(body) + 4) + body
def cstr(s): return (s.encode() if isinstance(s, str) else s) + b"\0"
def parse(name, sql, oids=()):
    return msg(b"P", cstr(name) + cstr(sql) + struct.pack("!h", len(oids)) + b"".join(struct.pack("!i", o) for o in oids))
def bind(portal, stmt, params=()):
    b = cstr(portal) + cstr(stmt) + struct.pack("!h", 0) + struct.pack("!H", len(params))
    for p in params: b += struct.pack("!i", len(p)) + p
    return msg(b"B", b + struct.pack("!h", 0))
def execute(portal, maxrows=0): return msg(b"E", cstr(portal) + struct.pack("!i", maxrows))
SYNC = msg(b"S")

class C:
    def __init__(self, port, extra=None):
        self.s = socket.create_connection(("127.0.0.1", port), timeout=5); self.buf = b""
        p = {"user": "u", "database": "db"}; p.update(extra or {})
        self.s.sendall(startup(p)); self.read()
    def read(self, n_ready=1, wait=5):
        out = []; t0 = time.time(); self.s.settimeout(0.5)
        while n_ready > 0 and time.time() - t0 < wait:
            while len(self.buf) >= 5 and n_ready > 0:
                ln = struct.unpack("!i", self.buf[1:5])[0]
                if len(self.buf) < 1 + ln: break
                t, b = self.buf[:1], self.buf[5:1 + ln]; self.buf = self.buf[1 + ln:]
                out.append((t, b))
                if t == b"Z": n_ready -= 1
            if n_ready <= 0: break
            try:
                d = self.s.recv(65536)
            except socket.timeout: continue
            if not d: out.append((b"EOF", b"")); break
            self.buf += d
        return out
    def q(self, sql, n_ready=1):
        self.s.sendall(msg(b"Q", cstr(sql))); return self.read(n_ready)

def fmt(ms):
    r = []
    for t, b in ms:
        if t in (b"E", b"N"):
            f = {x[:1].decode(): x[1:].decode("utf8", "replace") for x in b.split(b"\0") if x}
            r.append(f"{t.decode()}[{f.get('C')} {f.get('M')[:70]}]")
        elif t == b"Z": r.append(f"Z({b.decode()})")
        elif t == b"C": r.append(f"C({b[:-1].decode()})")
        elif t == b"D":
            n = struct.unpack("!h", b[:2])[0]; p = 2; vals = []
            for _ in range(n):
                ln = struct.unpack("!i", b[p:p + 4])[0]; p += 4
                if ln < 0: vals.append(None)
                else: vals.append(b[p:p + ln]); p += ln
            r.append(f"D{vals}")
        elif t in (b"S", b"K", b"R", b"T"): pass
        else: r.append(t.decode("latin1"))
    return " ".join(r)

def main():
    ap = argparse.ArgumentParser(); ap.add_argument("binary"); ap.add_argument("workdir")
    ap.add_argument("--port", type=int, default=55532); a = ap.parse_args()
    data = os.path.join(a.workdir, "proto-data"); shutil.rmtree(data, ignore_errors=True)
    os.makedirs(a.workdir, exist_ok=True)
    log = open(os.path.join(a.workdir, "proto-server.log"), "w")
    srv = subprocess.Popen([a.binary, "--data", data, "--listen", f"127.0.0.1:{a.port}"], stdout=log, stderr=log)
    try:
        for _ in range(100):
            try: socket.create_connection(("127.0.0.1", a.port), timeout=0.2).close(); break
            except OSError: time.sleep(0.1)
        c = C(a.port)
        c.q("create table t(id int primary key, s text)")
        print("1 invalid UTF-8 literal:")
        c.s.sendall(msg(b"Q", b"insert into t values (1, 'bad\xff\xfeutf')\0")); print("   insert ->", fmt(c.read()))
        print("   stored ->", fmt(c.q("select s, length(s), octet_length(s) from t where id = 1")))
        print("2 NUL inside bound text param:")
        c.s.sendall(parse("", "insert into t values (2, $1)") + bind("", "", [b"a\0b"]) + execute("") + SYNC)
        print("   ->", fmt(c.read())); print("   stored ->", fmt(c.q("select s, length(s) from t where id = 2")))
        print("3 E'..' with \\' followed by ';':")
        print("   ->", fmt(c.q(r"insert into t values (3, E'it\'s; ok')")))
        print("   control (no ';') ->", fmt(c.q(r"select E'it\'s ok'")))
        print("4 dollar quoting:")
        print("   ->", fmt(c.q("select $$a;b$$")))
        print("5 COPY sub-protocol messages outside COPY (PG ignores them silently):")
        c.s.sendall(msg(b"d", b"1\tx\n") + msg(b"c") + msg(b"f", b"oops\0") + msg(b"Q", cstr("select 'after'")))
        print("   ->", fmt(c.read(4)))
        print("6 FunctionCall ('F') in the middle of a pipeline (PG: one error, skip to Sync, ONE ReadyForQuery):")
        c.q("delete from t")
        c.s.sendall(parse("", "insert into t values (10, 'before')") + bind("", "") + execute("")
                    + msg(b"F", struct.pack("!i", 0))
                    + parse("", "insert into t values (11, 'after-error')") + bind("", "") + execute("") + SYNC)
        print("   ->", fmt(c.read(2)))
        print("   rows ->", fmt(c.q("select id, s from t order by id")))
        print("7 timeouts are not session-settable:")
        print("   SET statement_timeout ->", fmt(c.q("set statement_timeout = '5min'")))
        print("   SET lock_timeout      ->", fmt(c.q("set lock_timeout = 1000")))
        c2 = C(a.port, {"options": "-c statement_timeout=5min -c default_transaction_read_only=on"})
        print("   startup options=-c default_transaction_read_only=on, then CREATE TABLE ->", fmt(c2.q("create table ro_probe(x int)")))
        print("8 bind parameter count:")
        n = 32768
        print(f"   Parse with ${n} ->", fmt((c.s.sendall(parse("", f"select ${n}::int") + SYNC), c.read())[1]))
        print("9 connect latency (TCP connect + startup + ReadyForQuery), 40 samples:")
        ts = []
        for _ in range(40):
            t0 = time.perf_counter(); x = C(a.port); ts.append((time.perf_counter() - t0) * 1000); x.s.close()
        print(f"   min {min(ts):.1f} ms  median {statistics.median(ts):.1f} ms  max {max(ts):.1f} ms")
        log.flush(); print("server log:", open(log.name).read().strip().splitlines())
    finally:
        srv.kill(); srv.wait()

if __name__ == "__main__":
    main()
