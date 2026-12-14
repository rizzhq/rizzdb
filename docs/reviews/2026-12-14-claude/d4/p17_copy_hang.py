"""Extended-protocol COPY with Sync pipelined right after Execute (libpq PQexecParams style).
Observed: the server sends CopyInResponse then never answers CopyData/CopyDone or later queries."""
import time, socket
from pgw import *
c = Conn()
c.send(Q("DROP TABLE IF EXISTS cp3; CREATE TABLE cp3 (id INT PRIMARY KEY, v TEXT)")); c.until_ready()
c.send(P("", "COPY cp3 FROM STDIN") + B("", "") + E("") + S)
time.sleep(0.5)
c.send(msg(b"d", b"1\ta\n") + msg(b"c"))
c.s.settimeout(1)
raw = b""
t0 = time.time()
while time.time() - t0 < 20:
    try:
        d = c.s.recv(65536)
        if not d: print("EOF at", round(time.time()-t0,1)); break
        raw += d; print(round(time.time()-t0,1), d)
    except socket.timeout:
        pass
    if time.time() - t0 > 5 and b"Q" not in raw[:0]:
        pass
print("total raw", raw)
c.s.settimeout(1)
try:
    c.send(Q("SELECT 1"))
    t0 = time.time()
    while time.time() - t0 < 10:
        try:
            d = c.s.recv(65536)
            if not d: print("EOF"); break
            print("after Q:", d); break
        except socket.timeout: pass
    else: print("no response to SELECT 1 within 10s")
except OSError as e: print("send failed", e)
c2 = Conn(); c2.send(Q("SELECT count(*) FROM cp3")); print("other conn:", pretty(c2.until_ready()))
