#!/usr/bin/env python3
"""Raw-socket PostgreSQL wire probes + mutational fuzz against a throwaway rizzdb-server.

Starts `<binary> --data <workdir>/fuzz-data --listen 127.0.0.1:<port>` (optionally with a
password), then:
  1. deterministic pre-auth probes (bad lengths, truncated startup, slow startup, SSLRequest loops);
  2. deterministic post-auth probes (bad frame lengths, unknown tags, truncated Parse/Bind/Execute,
     COPY state confusion, huge parameter counts);
  3. seeded random mutation of valid extended-protocol pipelines.
After every case it checks the server still answers `SELECT 1` on a fresh connection and samples
RSS / thread count. Reports any crash, any case whose connection was neither answered nor closed
within the wait budget, and RSS/thread growth.

Usage: SRV-wire-fuzz.py <server-binary> <workdir> [--port 55510] [--iters 3000] [--seed 1]
"""
import argparse, json, os, random, shutil, socket, struct, subprocess, sys, threading, time

def startup(params, proto=196608):
    body = struct.pack("!i", proto)
    for k, v in params.items():
        body += k.encode() + b"\0" + v.encode() + b"\0"
    return struct.pack("!i", len(body) + 5) + body + b"\0"
def msg(tag, body=b""):
    return tag + struct.pack("!i", len(body) + 4) + body
def cstr(s):
    return (s.encode() if isinstance(s, str) else s) + b"\0"
def status(pid, key):
    try:
        for line in open(f"/proc/{pid}/status"):
            if line.startswith(key + ":"):
                return int(line.split()[1])
    except OSError:
        return -1
    return -1

class Conn:
    def __init__(self, port):
        self.s = socket.create_connection(("127.0.0.1", port), timeout=5)
        self.buf = b""
    def send(self, b):
        try:
            self.s.sendall(b); return True
        except OSError:
            return False
    def drain(self, wait, until_ready=False):
        """Read until peer closes, ReadyForQuery (if asked) or `wait` s pass. Returns (tags, closed)."""
        tags = []; closed = False; end = time.time() + wait
        while time.time() < end:
            while len(self.buf) >= 5:
                ln = struct.unpack("!i", self.buf[1:5])[0]
                if ln < 4 or len(self.buf) < 1 + ln: break
                tags.append(self.buf[:1].decode("latin1")); self.buf = self.buf[1 + ln:]
            if until_ready and tags and tags[-1] == "Z": break
            self.s.settimeout(max(0.01, min(0.25, end - time.time())))
            try:
                d = self.s.recv(1 << 16)
            except socket.timeout:
                continue
            except OSError:
                closed = True; break
            if not d:
                closed = True; break
            self.buf += d
        return tags, closed
    def login(self):
        self.send(startup({"user": "fuzz", "database": "db"}))
        tags, closed = self.drain(5, until_ready=True)
        return (not closed) and tags[-1:] == ["Z"]
    def close(self):
        try: self.s.close()
        except OSError: pass

def alive(port):
    try:
        c = Conn(port)
        ok = c.login() and c.send(msg(b"Q", cstr("SELECT 1")))
        tags, _ = c.drain(5, until_ready=True)
        c.close()
        return ok and "D" in tags
    except OSError:
        return False

def parse(name, sql, oids=()):
    return msg(b"P", cstr(name) + cstr(sql) + struct.pack("!h", len(oids)) + b"".join(struct.pack("!i", o) for o in oids))
def bind(portal, stmt, params=(), fmts=(), rfmts=()):
    b = cstr(portal) + cstr(stmt) + struct.pack("!h", len(fmts)) + b"".join(struct.pack("!h", f) for f in fmts)
    b += struct.pack("!h", len(params))
    for p in params:
        b += struct.pack("!i", -1) if p is None else struct.pack("!i", len(p)) + p
    b += struct.pack("!h", len(rfmts)) + b"".join(struct.pack("!h", f) for f in rfmts)
    return msg(b"B", b)
def execute(portal, maxrows=0):
    return msg(b"E", cstr(portal) + struct.pack("!i", maxrows))
def describe(kind, name):
    return msg(b"D", kind + cstr(name))
SYNC = msg(b"S"); FLUSH = msg(b"H"); TERM = msg(b"X")

PREAUTH = {
    "len_zero": struct.pack("!i", 0),
    "len_neg": struct.pack("!i", -1),
    "len_7": struct.pack("!i", 7) + b"abc",
    "len_huge": struct.pack("!i", 0x7FFFFFFF) + b"x" * 64,
    "len_64k_plus": struct.pack("!i", 65537) + b"\0" * 100,
    "bad_proto": struct.pack("!ii", 8, 0x00020000),
    "proto_3_2": struct.pack("!ii", 9, 0x00030002) + b"\0",
    "no_terminator": struct.pack("!ii", 13, 196608) + b"user\0",
    "garbage_http": b"GET / HTTP/1.1\r\nHost: x\r\n\r\n",
    "cancel_short": struct.pack("!ii", 8, 80877102),
    "cancel_bogus": struct.pack("!iiII", 16, 80877102, 1, 1),
    "ssl_then_garbage": struct.pack("!ii", 8, 80877103) + b"\x16\x03\x01" + b"A" * 300,
    "ssl_x50": struct.pack("!ii", 8, 80877103) * 50,
    "gssenc": struct.pack("!ii", 8, 80877104),
    "startup_64k_params": startup({"user": "u", "options": "x" * 60000}),
    "startup_many_params": startup({f"k{i}": "v" for i in range(5000)}),
    "startup_no_user": startup({"database": "db"}),
    "startup_nul_user": startup({"user": ""}),
}

def postauth_cases():
    big = 16 * 1024 * 1024
    return {
        "frame_len_3": b"Q" + struct.pack("!i", 3),
        "frame_len_neg": b"Q" + struct.pack("!i", -5) + b"abc",
        "frame_len_over_cap": b"Q" + struct.pack("!i", big + 5) + b"x" * 100,
        "frame_len_truncated_body": b"Q" + struct.pack("!i", 1000) + b"SELECT 1",
        "unknown_tags": b"".join(msg(bytes([t])) for t in range(256) if bytes([t]) not in (b"X",)) + SYNC,
        "q_no_nul": msg(b"Q", b"SELECT 1"),
        "q_empty_body": msg(b"Q", b""),
        "q_only_nul": msg(b"Q", b"\0"),
        "q_embedded_nul": msg(b"Q", b"SELECT 'a\0b'\0"),
        "q_invalid_utf8": msg(b"Q", b"SELECT '\xff\xfe\xc0'\0"),
        "parse_truncated": msg(b"P", b"s\0SELECT 1") + SYNC,
        "parse_neg_oids": msg(b"P", cstr("") + cstr("SELECT 1") + struct.pack("!h", -1)) + SYNC,
        "parse_32767_oids_short": msg(b"P", cstr("") + cstr("SELECT 1") + struct.pack("!h", 32767)) + SYNC,
        "bind_truncated": parse("", "SELECT $1::int") + msg(b"B", cstr("") + cstr("") + struct.pack("!hh", 0, 1) + struct.pack("!i", 100) + b"1") + SYNC,
        "bind_neg_counts": parse("", "SELECT 1") + msg(b"B", cstr("") + cstr("") + struct.pack("!h", -3)) + SYNC,
        "bind_param_len_maxint": parse("", "SELECT $1::int") + msg(b"B", cstr("") + cstr("") + struct.pack("!hh", 0, 1) + struct.pack("!i", 0x7FFFFFFF)) + SYNC,
        "bind_fmt_7": parse("", "SELECT $1::int") + bind("", "", [b"1"], fmts=[7]) + SYNC,
        "bind_bin_wrong_len": parse("", "SELECT $1", oids=[23]) + bind("", "", [b"\x01"], fmts=[1]) + execute("") + SYNC,
        "bind_bin_each_oid": b"".join(parse("", "SELECT $1", oids=[o]) + bind("", "", [b"\xff" * n], fmts=[1], rfmts=[1]) + execute("")
                                      + SYNC for o in (16, 17, 20, 21, 23, 25, 114, 700, 701, 1042, 1043, 1082, 1083, 1114, 1184, 1186, 1700, 2950, 3802)
                                      for n in (0, 1, 3, 4, 8, 9, 16, 17)),
        "execute_unknown_portal": execute("nope") + SYNC,
        "execute_truncated": msg(b"E", b"p") + SYNC,
        "execute_neg_rows": parse("", "SELECT 1") + bind("", "") + execute("", -2147483648) + SYNC,
        "describe_bad_kind": msg(b"D", b"Zx\0") + SYNC,
        "describe_empty": msg(b"D", b"") + SYNC,
        "close_empty": msg(b"C", b"") + SYNC,
        "sync_storm": SYNC * 5000,
        "flush_storm": FLUSH * 5000 + SYNC,
        "pipeline_no_sync": parse("", "SELECT 1") + bind("", "") + execute(""),
        "error_then_msgs_then_sync": parse("", "SELEC") + bind("", "") + execute("") + parse("", "SELECT 2") + SYNC + msg(b"Q", cstr("SELECT 3")),
        "copy_data_outside_copy": msg(b"d", b"1\tx\n") + msg(b"c") + msg(b"Q", cstr("SELECT 1")),
        "copy_in_then_query": msg(b"Q", cstr("COPY fz FROM STDIN")) + msg(b"Q", cstr("SELECT 1")) + msg(b"c") + msg(b"Q", cstr("SELECT 2")),
        "copy_in_fail": msg(b"Q", cstr("COPY fz FROM STDIN")) + msg(b"d", b"1\ta\n") + msg(b"f", cstr("nope")) + msg(b"Q", cstr("SELECT count(*) FROM fz")),
        "copy_in_bad_row_then_more": msg(b"Q", cstr("COPY fz FROM STDIN")) + msg(b"d", b"notanint\ta\n") + msg(b"d", b"2\tb\n") * 100 + msg(b"c") + msg(b"Q", cstr("SELECT count(*) FROM fz")),
        "copy_in_split_rows": msg(b"Q", cstr("COPY fz FROM STDIN")) + msg(b"d", b"9000\tsp") + msg(b"d", b"lit\n9001") + msg(b"d", b"\t\\N\n") + msg(b"c") + msg(b"Q", cstr("DELETE FROM fz WHERE id >= 9000")),
        "copy_in_no_done_then_eof": msg(b"Q", cstr("COPY fz FROM STDIN")) + msg(b"d", b"77\tx\n"),
        "copy_ext_protocol": parse("", "COPY fz FROM STDIN") + bind("", "") + execute("") + msg(b"d", b"8000\tz\n") + msg(b"c") + SYNC + msg(b"Q", cstr("DELETE FROM fz WHERE id = 8000")),
        "many_statements": b"".join(parse(f"s{i}", "SELECT 1") for i in range(400)) + SYNC,
        "many_portals": parse("s", "SELECT 1") + b"".join(bind(f"p{i}", "s") for i in range(200)) + SYNC,
        "multi_4097": msg(b"Q", cstr(";".join(["SELECT 1"] * 4097))),
        "terminate_mid_txn": msg(b"Q", cstr("BEGIN; INSERT INTO fz VALUES (424242, 'ghost')")) + TERM,
    }

def mutate(rnd, data):
    b = bytearray(data)
    for _ in range(rnd.randint(1, 4)):
        op = rnd.randint(0, 6)
        if not b: break
        i = rnd.randrange(len(b))
        if op == 0: b[i] = rnd.randrange(256)
        elif op == 1: b[i] ^= 1 << rnd.randrange(8)
        elif op == 2: del b[i:i + rnd.randint(1, 8)]
        elif op == 3: b[i:i] = bytes(rnd.randrange(256) for _ in range(rnd.randint(1, 8)))
        elif op == 4: b[i:i + 4] = struct.pack("!i", rnd.choice([-1, 0, 3, 4, 5, 0x7FFFFFFF, 0x1000000, 65535, 32768]))
        elif op == 5: b[i:i + 2] = struct.pack("!h", rnd.choice([-1, 0, 1, 2, 32767, -32768]))
        else: b = b[:i]
    return bytes(b)

def seeds():
    return [
        parse("", "SELECT id, s FROM fz WHERE id >= $1 ORDER BY id", [23]) + bind("", "", [b"1"]) + describe(b"P", "") + execute("", 2) + execute("", 0) + SYNC,
        parse("a", "INSERT INTO fz VALUES ($1, $2) ON CONFLICT (id) DO NOTHING") + describe(b"S", "a") + bind("", "a", [b"5", b"five"]) + execute("") + SYNC + msg(b"C", b"Sa\0") + SYNC,
        parse("", "SELECT $1::bigint, $2::text, $3::bool", [20, 25, 16]) + bind("", "", [struct.pack("!q", 7), b"t", b"\x01"], fmts=[1, 0, 1], rfmts=[1, 0, 1]) + execute("") + SYNC,
        msg(b"Q", cstr("BEGIN")) + parse("", "UPDATE fz SET s = $1 WHERE id = $2") + bind("", "", [b"u", b"1"]) + execute("") + SYNC + msg(b"Q", cstr("ROLLBACK")),
        msg(b"Q", cstr("COPY fz FROM STDIN")) + msg(b"d", b"600\ta\n601\tb\n") + msg(b"c") + msg(b"Q", cstr("DELETE FROM fz WHERE id >= 600")),
        msg(b"Q", cstr("COPY fz TO STDOUT")) + msg(b"Q", cstr("SET application_name = 'x'; SHOW ALL; RESET ALL")),
        msg(b"Q", cstr("BEGIN; SAVEPOINT a; SELECT 1/0; ROLLBACK TO a; RELEASE a; COMMIT")),
    ]

def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("binary"); ap.add_argument("workdir")
    ap.add_argument("--port", type=int, default=55510)
    ap.add_argument("--iters", type=int, default=3000)
    ap.add_argument("--seed", type=int, default=1)
    a = ap.parse_args()
    data = os.path.join(a.workdir, "fuzz-data")
    shutil.rmtree(data, ignore_errors=True); os.makedirs(a.workdir, exist_ok=True)
    log = open(os.path.join(a.workdir, "fuzz-server.log"), "w")
    proc = subprocess.Popen([a.binary, "--data", data, "--listen", f"127.0.0.1:{a.port}"], stdout=log, stderr=subprocess.STDOUT)
    for _ in range(100):
        if alive(a.port): break
        time.sleep(0.1)
    else:
        sys.exit("server did not start")
    c = Conn(a.port); c.login()
    c.send(msg(b"Q", cstr("CREATE TABLE fz (id INT PRIMARY KEY, s TEXT); INSERT INTO fz VALUES (1,'a'),(2,'b'),(3,'c')"))); c.drain(5, True); c.close()
    out = {"crashes": [], "not_closed_nor_answered": [], "notes": {}, "rss_kb": [], "threads": []}
    rss0, thr0 = status(proc.pid, "VmRSS"), status(proc.pid, "Threads")

    def check(name):
        if proc.poll() is not None or not alive(a.port):
            out["crashes"].append({"case": name, "rc": proc.poll()}); return False
        return True

    def pre_case(name, payload):
        c = Conn(a.port); c.send(payload); t0 = time.time()
        tags, closed = c.drain(13)
        out["notes"]["pre:" + name] = {"tags": "".join(tags)[:40], "closed": closed, "secs": round(time.time() - t0, 1)}
        if not closed and not tags: out["not_closed_nor_answered"].append("pre:" + name)
        c.close()
    items = list(PREAUTH.items())
    for i in range(0, len(items), 6):  # stay well under the 32 pre-auth slots
        ts = [threading.Thread(target=pre_case, args=it) for it in items[i:i + 6]]
        [t.start() for t in ts]; [t.join() for t in ts]
        if not check("pre:" + ",".join(n for n, _ in items[i:i + 6])): break
    # slowloris: one byte of a valid startup per second must be cut at the auth deadline
    c = Conn(a.port); t0 = time.time(); pkt = startup({"user": "slow"}); closed = False
    for ch in pkt[:-1]:
        if not c.send(bytes([ch])): closed = True; break
        _, closed = c.drain(1.0)
        if closed: break
    out["notes"]["pre:slowloris_closed_after_s"] = round(time.time() - t0, 1) if closed else None
    c.close()

    def post_case(name, payload):
        c = Conn(a.port)
        if not c.login():
            out["notes"]["post:" + name] = "login failed"; return
        c.send(payload); t0 = time.time()
        tags, closed = c.drain(8)
        # a still-open connection must stay usable: Sync, then a marker query
        usable = None
        if not closed:
            c.send(SYNC + msg(b"Q", cstr("SELECT 12345")))
            end = time.time() + 40; t2 = []
            while time.time() < end and "D" not in t2:
                more, closed2 = c.drain(1.0)
                t2 += more
                if closed2: break
            usable = "D" in t2
            tags += t2
        out["notes"]["post:" + name] = {"tags": "".join(tags)[-60:], "closed": closed, "usable_after": usable, "secs": round(time.time() - t0, 1)}
        if not closed and usable is False: out["not_closed_nor_answered"].append("post:" + name)
        c.close()
    items = list(postauth_cases().items())
    for i in range(0, len(items), 8):
        ts = [threading.Thread(target=post_case, args=it) for it in items[i:i + 8]]
        [t.start() for t in ts]; [t.join() for t in ts]
        if not check("post:" + ",".join(n for n, _ in items[i:i + 8])): break
    out["rss_kb"].append(status(proc.pid, "VmRSS")); out["threads"].append(status(proc.pid, "Threads"))

    rnd = random.Random(a.seed); ss = seeds(); hung = 0
    for i in range(a.iters):
        if out["crashes"]: break
        payload = mutate(rnd, rnd.choice(ss))
        try:
            c = Conn(a.port)
            if not c.login():
                out["crashes"].append({"case": f"fuzz#{i} login", "hex": payload.hex()[:400]}); break
            c.send(payload); c.send(SYNC)
            tags, closed = c.drain(0.05)
            c.close()
        except OSError as e:
            out["notes"][f"fuzz#{i}"] = str(e)
        if i % 100 == 99:
            if not check(f"fuzz#{i}"):
                out["crashes"][-1]["hex"] = payload.hex()[:400]; break
            out["rss_kb"].append(status(proc.pid, "VmRSS")); out["threads"].append(status(proc.pid, "Threads"))
    time.sleep(3)
    check("final")
    out["rss_kb_start_end"] = [rss0, status(proc.pid, "VmRSS")]
    out["threads_start_end"] = [thr0, status(proc.pid, "Threads")]
    c = Conn(a.port); c.login(); c.send(msg(b"Q", cstr("SELECT count(*) FROM fz WHERE id = 424242"))); out["notes"]["ghost_row_tags"] = "".join(c.drain(3, True)[0]); c.close()
    proc.kill(); proc.wait(); log.close()
    lg = open(os.path.join(a.workdir, "fuzz-server.log")).read()
    out["server_log_panics"] = lg.count("panicked at")
    out["server_log_tail"] = lg.strip().splitlines()[-6:]
    v = subprocess.run([a.binary, "verify", "--data", data], capture_output=True, text=True)
    out["verify"] = (v.stdout + v.stderr).strip().splitlines()[-1:]
    print(json.dumps(out, indent=1))

if __name__ == "__main__":
    main()
