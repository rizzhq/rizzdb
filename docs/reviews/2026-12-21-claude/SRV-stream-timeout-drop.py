#!/usr/bin/env python3
"""statement_timeout / CancelRequest while streaming rows to a client that is briefly not reading.

docs/postgresql-compatibility.md DIFF-41 says: "Sends ErrorResponse (57014) + ReadyForQuery
cleanly on the same session ... None (closed)". That holds only while the client drains the
socket without pause. When the server is blocked in a socket write at the moment the statement
deadline (or a cancel) fires, `ClientStream::check_write_abort` (crates/rizzdb-server/src/wire.rs)
turns it into an io::Error and the connection is dropped without any ErrorResponse.

Usage: SRV-stream-timeout-drop.py <server-binary> <workdir> [--port 55530]
Starts its own server (--statement-timeout-secs 2), raw sockets only, kills the server at the end.
"""
import argparse, os, shutil, socket, struct, subprocess, sys, threading, time

def startup(params):
    body = struct.pack("!i", 196608)
    for k, v in params.items():
        body += k.encode() + b"\0" + v.encode() + b"\0"
    body += b"\0"
    return struct.pack("!i", len(body) + 4) + body
def msg(tag, body=b""):
    return tag + struct.pack("!i", len(body) + 4) + body
def q(sql): return msg(b"Q", sql.encode() + b"\0")

class Conn:
    def __init__(self, port):
        self.s = socket.create_connection(("127.0.0.1", port), timeout=10)
        # small receive buffer so the server's send buffer fills as soon as we pause
        self.buf = b""; self.key = None
        self.s.sendall(startup({"user": "u", "database": "db"}))
        for t, b in self.until_ready():
            if t == b"K": self.key = b
    def until_ready(self, timeout=30):
        out = []; t0 = time.time()
        while time.time() - t0 < timeout:
            while len(self.buf) >= 5:
                ln = struct.unpack("!i", self.buf[1:5])[0]
                if len(self.buf) < 1 + ln: break
                t, b = self.buf[:1], self.buf[5:1 + ln]; self.buf = self.buf[1 + ln:]
                out.append((t, b))
                if t == b"Z": return out
            d = self.s.recv(1 << 16)
            if not d: out.append((b"EOF", b"")); return out
            self.buf += d
        out.append((b"TIMEOUT", b"")); return out

def err_fields(b):
    return {x[:1].decode(): x[1:].decode("utf8", "replace") for x in b.split(b"\0") if x}

def stream(port, pause_at, pause_len, cancel_at=None):
    """Runs the big query; reads continuously except for one pause. Returns a result line."""
    c = Conn(port)
    c.s.sendall(q("select * from big a, big b"))
    t0 = time.time(); rows = 0; paused = False; tail = []
    if cancel_at is not None:
        def cancel():
            k = socket.create_connection(("127.0.0.1", port), timeout=5)
            k.sendall(struct.pack("!ii", 16, 80877102) + c.key); k.close()
        threading.Timer(cancel_at, cancel).start()
    while True:
        el = time.time() - t0
        if not paused and pause_len and el >= pause_at:
            time.sleep(pause_len); paused = True
        try:
            d = c.s.recv(1 << 16)
        except (ConnectionResetError, socket.timeout) as e:
            tail.append(type(e).__name__); break
        if not d: tail.append("EOF"); break
        c.buf += d
        done = False
        while len(c.buf) >= 5:
            ln = struct.unpack("!i", c.buf[1:5])[0]
            if len(c.buf) < 1 + ln: break
            t, b = c.buf[:1], c.buf[5:1 + ln]; c.buf = c.buf[1 + ln:]
            if t == b"D": rows += 1
            elif t == b"E":
                f = err_fields(b); tail.append(f"ErrorResponse {f.get('C')} {f.get('M')}")
            elif t == b"Z": tail.append("ReadyForQuery"); done = True
        if done: break
    el = time.time() - t0
    usable = "n/a"
    if tail and tail[-1] == "ReadyForQuery":
        c.s.sendall(q("select 1"))
        r = c.until_ready(5); usable = "yes" if r and r[-1][0] == b"Z" else "NO"
    else:
        usable = "NO (connection closed by server)"
    c.s.close()
    return f"{el:5.2f}s rows={rows:<8} end={' + '.join(tail)}  session usable after: {usable}"

def main():
    ap = argparse.ArgumentParser(); ap.add_argument("binary"); ap.add_argument("workdir")
    ap.add_argument("--port", type=int, default=55530); a = ap.parse_args()
    data = os.path.join(a.workdir, "stream-timeout-data"); shutil.rmtree(data, ignore_errors=True)
    os.makedirs(a.workdir, exist_ok=True)
    log = open(os.path.join(a.workdir, "stream-timeout-server.log"), "w")
    srv = subprocess.Popen([a.binary, "--data", data, "--listen", f"127.0.0.1:{a.port}",
                            "--statement-timeout-secs", "2"], stdout=log, stderr=log)
    try:
        for _ in range(100):
            try: socket.create_connection(("127.0.0.1", a.port), timeout=0.2).close(); break
            except OSError: time.sleep(0.1)
        c = Conn(a.port)
        for sql in ("create table big(id int primary key, s text)",
                    "insert into big select i, repeat('x', 100) from generate_series(1, 3000) as t(i)"):
            c.s.sendall(q(sql)); c.until_ready()
        c.s.close()
        print("server: --statement-timeout-secs 2; query: select * from big a, big b (9M rows)")
        print("A reader never pauses              :", stream(a.port, 0, 0))
        print("B reader pauses 0.5s before t=2s    :", stream(a.port, 1.8, 0.5))
        print("C reader pauses 0.5s at t=0.5s only :", stream(a.port, 0.5, 0.5))
        print("D CancelRequest at 0.5s, no pause   :", stream(a.port, 0, 0, cancel_at=0.5))
        print("E CancelRequest in a 0.8s read pause:", stream(a.port, 0.3, 0.8, cancel_at=0.6))
        log.flush()
        print("server log:", open(log.name).read().strip().splitlines())
    finally:
        srv.kill(); srv.wait()

if __name__ == "__main__":
    main()
