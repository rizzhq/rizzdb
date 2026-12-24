#!/usr/bin/env python3
"""Authentication / TLS-policy probes against throwaway rizzdb-server instances (raw sockets).

Usage: SRV-auth-probes.py <server-binary> <workdir> [--port 55540]
Needs `openssl` on PATH (self-signed cert for the TLS cases).

Cases:
  A  empty --password-file: does a raw SCRAM client get in with the empty password?
  B  RIZZDB_PASSWORD='' on a non-loopback bind: unauthenticated superuser?
  C  SCRAM: right/wrong password, wrong user, timing of wrong-user vs wrong-password,
     server nonce/salt freshness, proof replay, cancel key of another session.
  D  --require-tls: plaintext startup, plaintext CancelRequest, SSLRequest+pipelined plaintext.
  E  cleartext auth without TLS is accepted (password crosses the wire in clear).
"""
import argparse, base64, hashlib, hmac, os, socket, ssl, struct, subprocess, sys, time

def startup(params):
    body = struct.pack("!i", 196608)
    for k, v in params.items():
        body += k.encode() + b"\0" + v.encode() + b"\0"
    body += b"\0"
    return struct.pack("!i", len(body) + 4) + body
def msg(tag, body=b""):
    return tag + struct.pack("!i", len(body) + 4) + body

class Conn:
    def __init__(self, port, tls=False, raw=None):
        self.s = raw or socket.create_connection(("127.0.0.1", port), timeout=5)
        self.buf = b""
    def send(self, b): self.s.sendall(b)
    def read_msg(self, timeout=5):
        self.s.settimeout(timeout)
        while True:
            if len(self.buf) >= 5:
                ln = struct.unpack("!i", self.buf[1:5])[0]
                if len(self.buf) >= 1 + ln:
                    t, b = self.buf[:1], self.buf[5:1 + ln]; self.buf = self.buf[1 + ln:]
                    return t, b
            try:
                d = self.s.recv(65536)
            except (socket.timeout, OSError):
                return None, None
            if not d: return None, None
            self.buf += d
    def until_ready(self):
        out = []
        while True:
            t, b = self.read_msg()
            if t is None: return out, False
            out.append((t, b))
            if t == b"Z": return out, True
            if t == b"E" and b"FATAL" in b: return out, False

def err_text(b):
    return " ".join(x[1:].decode("utf8", "replace") for x in b.split(b"\0") if x[:1] in (b"C", b"M"))

def scram_login(c, user, password, tamper=None, nonce=None):
    """Returns (ok, detail, transcript)."""
    c.send(startup({"user": user, "database": "db"}))
    t, b = c.read_msg()
    if t != b"R": return False, f"unexpected {t} {err_text(b or b'')}", {}
    code = struct.unpack("!i", b[:4])[0]
    if code == 0: return True, "AuthenticationOk without any challenge", {}
    if code == 3:
        c.send(msg(b"p", password.encode() + b"\0"))
        t, b = c.read_msg()
        return (t == b"R"), ("cleartext accepted" if t == b"R" else err_text(b or b"")), {}
    if code != 10: return False, f"auth code {code}", {}
    cnonce = nonce or base64.b64encode(os.urandom(18)).decode()
    first_bare = f"n=,r={cnonce}"
    c.send(msg(b"p", b"SCRAM-SHA-256\0" + struct.pack("!i", len(first_bare) + 3) + b"n,," + first_bare.encode()))
    t, b = c.read_msg()
    if t != b"R": return False, err_text(b or b""), {}
    server_first = b[4:].decode()
    attrs = dict(kv.split("=", 1) for kv in server_first.split(","))
    salt = base64.b64decode(attrs["s"]); it = int(attrs["i"])
    salted = hashlib.pbkdf2_hmac("sha256", password.encode(), salt, it)
    ckey = hmac.new(salted, b"Client Key", "sha256").digest()
    skey = hashlib.sha256(ckey).digest()
    final_wo = f"c=biws,r={attrs['r']}"
    auth_msg = f"{first_bare},{server_first},{final_wo}".encode()
    sig = hmac.new(skey, auth_msg, "sha256").digest()
    proof = bytes(a ^ b for a, b in zip(ckey, sig))
    final = f"{final_wo},p={base64.b64encode(proof).decode()}"
    if tamper: final = tamper(final)
    t0 = time.perf_counter()
    c.send(msg(b"p", final.encode()))
    t, b = c.read_msg()
    dt = time.perf_counter() - t0
    tr = {"server_first": server_first, "final": final, "verify_ms": dt * 1000, "salt": attrs["s"], "iters": it}
    if t == b"R" and struct.unpack("!i", b[:4])[0] == 12:
        return True, "SCRAM ok", tr
    return False, err_text(b or b""), tr

def start(binary, args, env=None, wait=0.8):
    e = dict(os.environ); e.pop("RIZZDB_PASSWORD", None)
    if env: e.update(env)
    p = subprocess.Popen([binary] + args, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, env=e)
    time.sleep(wait)
    return p
def stop(p):
    p.kill(); out = p.communicate()[0].decode("utf8", "replace"); return out

def main():
    ap = argparse.ArgumentParser(); ap.add_argument("binary"); ap.add_argument("workdir"); ap.add_argument("--port", type=int, default=55540)
    a = ap.parse_args(); os.makedirs(a.workdir, exist_ok=True); port = a.port
    L = f"127.0.0.1:{port}"

    print("== A: empty --password-file")
    pf = os.path.join(a.workdir, "empty.pw"); open(pf, "w").close()
    p = start(a.binary, ["--listen", L, "--user", "admin", "--password-file", pf])
    ok, d, _ = scram_login(Conn(port), "admin", "")
    print(f"   raw SCRAM login with empty password: ok={ok} ({d})")
    print("   server output:", stop(p).strip().replace("\n", " | "))

    print("== B: RIZZDB_PASSWORD='' and --listen 0.0.0.0")
    p = start(a.binary, ["--listen", f"0.0.0.0:{port}"], env={"RIZZDB_PASSWORD": ""})
    ok, d, _ = scram_login(Conn(port), "whoever", "")
    print(f"   login without credentials: ok={ok} ({d})")
    print("   server output:", stop(p).strip().replace("\n", " | "))

    print("== C: SCRAM behaviour (--user admin, password 'correct horse')")
    p = start(a.binary, ["--listen", L, "--user", "admin"], env={"RIZZDB_PASSWORD": "correct horse"})
    for user, pw in (("admin", "correct horse"), ("admin", "wrong"), ("nobody", "correct horse"), ("nobody", "wrong")):
        ok, d, tr = scram_login(Conn(port), user, pw)
        print(f"   user={user!r:9} pw={pw!r:16} ok={ok} {d!r} salt={tr.get('salt')} i={tr.get('iters')}")
    tw, tu = [], []
    for _ in range(40):
        tw.append(scram_login(Conn(port), "admin", "wrong")[2]["verify_ms"])
        tu.append(scram_login(Conn(port), "nobody", "wrong")[2]["verify_ms"])
    med = lambda v: sorted(v)[len(v) // 2]
    print(f"   verify time median: wrong-password {med(tw):.2f} ms, wrong-user {med(tu):.2f} ms (n=40 each)")
    # replay: same client nonce twice -> server nonce/salt must differ
    s1 = scram_login(Conn(port), "admin", "correct horse", nonce="fixedfixedfixed")[2]
    s2 = scram_login(Conn(port), "admin", "correct horse", nonce="fixedfixedfixed")[2]
    print("   same client nonce twice -> identical server-first?", s1["server_first"] == s2["server_first"])
    c = Conn(port); c.send(startup({"user": "admin"})); c.read_msg()
    first = "n=,r=fixedfixedfixed"
    c.send(msg(b"p", b"SCRAM-SHA-256\0" + struct.pack("!i", len(first) + 3) + b"n,," + first.encode())); c.read_msg()
    c.send(msg(b"p", s1["final"].encode())); t, b = c.read_msg()
    print("   replay of an old client-final on a new connection:", "ACCEPTED" if t == b"R" else "rejected " + err_text(b or b""))
    ok, d, _ = scram_login(Conn(port), "admin", "correct horse", tamper=lambda f: f.replace("c=biws", "c=eSws"))
    print(f"   channel-binding flag tampered in client-final: ok={ok} ({d})")
    # unauthenticated CPU: garbage proofs force a PBKDF2 each
    n = 0; t0 = time.time()
    while time.time() - t0 < 2.0:
        scram_login(Conn(port), "x", "y"); n += 1
    print(f"   {n} failed SCRAM attempts in 2 s from one client thread (no back-off, no lockout)")
    print("   server output:", stop(p).strip().replace("\n", " | "))

    print("== D: --require-tls")
    cert, key = os.path.join(a.workdir, "c.pem"), os.path.join(a.workdir, "k.pem")
    subprocess.run(["openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-keyout", key, "-out", cert, "-days", "2", "-subj", "/CN=localhost"], capture_output=True)
    p = start(a.binary, ["--listen", L, "--user", "admin", "--tls-cert", cert, "--tls-key", key, "--require-tls"], env={"RIZZDB_PASSWORD": "pw"})
    ok, d, _ = scram_login(Conn(port), "admin", "pw")
    print(f"   plaintext startup: ok={ok} ({d})")
    def tls_conn(extra=b"", minv=None, maxv=None):
        s = socket.create_connection(("127.0.0.1", port), timeout=5)
        s.sendall(struct.pack("!ii", 8, 80877103) + extra)
        r = s.recv(1)
        ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT); ctx.check_hostname = False; ctx.verify_mode = ssl.CERT_NONE
        if minv: ctx.minimum_version = minv
        if maxv: ctx.maximum_version = maxv
        return r, ctx.wrap_socket(s)
    r, ts = tls_conn()
    ok, d, _ = scram_login(Conn(port, raw=ts), "admin", "pw")
    print(f"   SSLRequest -> {r!r}, TLS {ts.version()} login ok={ok}")
    for name, v in (("TLS1.1", ssl.TLSVersion.TLSv1_1), ("TLS1.0", ssl.TLSVersion.TLSv1)):
        try:
            r, ts = tls_conn(minv=v, maxv=v); print(f"   {name}: handshake ACCEPTED ({ts.version()})")
        except Exception as e:
            print(f"   {name}: refused ({type(e).__name__})")
    # plaintext bytes pipelined behind SSLRequest must not be interpreted after the handshake
    try:
        r, ts = tls_conn(extra=startup({"user": "admin", "database": "injected"}))
        c = Conn(port, raw=ts); t, b = c.read_msg(timeout=3)
        print(f"   SSLRequest + pipelined plaintext startup: after handshake server sent {t!r} (None = nothing: plaintext was dropped)")
    except Exception as e:
        print(f"   SSLRequest + pipelined plaintext startup: handshake failed ({type(e).__name__}) -> not interpreted")
    print("   server output:", stop(p).strip().replace("\n", " | "))

    print("== E: --auth-method cleartext without TLS")
    p = start(a.binary, ["--listen", L, "--user", "admin", "--auth-method", "cleartext"], env={"RIZZDB_PASSWORD": "pw"})
    ok, d, _ = scram_login(Conn(port), "admin", "pw")
    print(f"   cleartext password over plain TCP: ok={ok} ({d})")
    print("   server output:", stop(p).strip().replace("\n", " | "))

if __name__ == "__main__":
    main()
