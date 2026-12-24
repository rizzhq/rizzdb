"""Minimal raw pgwire client for probing."""
import socket
import struct

PORT = 55434


def cstr(s):
    return s.encode() + b"\0"


def msg(tag, body=b""):
    return tag + struct.pack("!i", len(body) + 4) + body


class Conn:
    def __init__(self, port=PORT, user="x", password=None, startup=True, timeout=10):
        self.s = socket.create_connection(("127.0.0.1", port), timeout=timeout)
        self.buf = b""
        if startup:
            self.startup(user, password)

    def startup(self, user="x", password=None):
        body = struct.pack("!i", 196608) + cstr("user") + cstr(user) + cstr("database") + cstr("x") + b"\0"
        self.s.sendall(struct.pack("!i", len(body) + 4) + body)
        while True:
            t, b = self.read()
            if t == b"R":
                code = struct.unpack("!i", b[:4])[0]
                if code == 3:
                    self.s.sendall(msg(b"p", cstr(password or "")))
            if t == b"K":
                self.pid, self.key = struct.unpack("!II", b)
            if t == b"E":
                raise RuntimeError(parse_err(b))
            if t == b"Z":
                return

    def recvn(self, n):
        while len(self.buf) < n:
            d = self.s.recv(65536)
            if not d:
                raise EOFError("closed")
            self.buf += d
        out, self.buf = self.buf[:n], self.buf[n:]
        return out

    def read(self):
        t = self.recvn(1)
        ln = struct.unpack("!i", self.recvn(4))[0]
        return t, self.recvn(ln - 4)

    def send(self, data):
        self.s.sendall(data)

    def until_ready(self):
        out = []
        while True:
            t, b = self.read()
            out.append((t, b))
            if t == b"Z":
                return out

    def close(self):
        try:
            self.s.sendall(msg(b"X"))
        except OSError:
            pass
        self.s.close()


def parse_msg(tag, oids=()):
    return msg(b"P", cstr("") + cstr("") + struct.pack("!h", 0)) if False else None


def P(name, sql, oids=()):
    return msg(b"P", cstr(name) + cstr(sql) + struct.pack("!h", len(oids)) + b"".join(struct.pack("!i", o) for o in oids))


def B(portal, stmt, params=(), pfmts=(), rfmts=()):
    body = cstr(portal) + cstr(stmt) + struct.pack("!h", len(pfmts)) + b"".join(struct.pack("!h", f) for f in pfmts)
    body += struct.pack("!h", len(params))
    for p in params:
        if p is None:
            body += struct.pack("!i", -1)
        else:
            if isinstance(p, str):
                p = p.encode()
            body += struct.pack("!i", len(p)) + p
    body += struct.pack("!h", len(rfmts)) + b"".join(struct.pack("!h", f) for f in rfmts)
    return msg(b"B", body)


def D(kind, name):
    return msg(b"D", kind + cstr(name))


def E(portal, maxrows=0):
    return msg(b"E", cstr(portal) + struct.pack("!i", maxrows))


def C(kind, name):
    return msg(b"C", kind + cstr(name))


S = msg(b"S")
H = msg(b"H")


def Q(sql):
    return msg(b"Q", cstr(sql))


def parse_err(b):
    fields = {}
    for part in b.split(b"\0"):
        if part:
            fields[chr(part[0])] = part[1:].decode(errors="replace")
    return f"{fields.get('C')}: {fields.get('M')}"


def parse_rowdesc(b):
    n = struct.unpack("!h", b[:2])[0]
    off = 2
    cols = []
    for _ in range(n):
        end = b.index(b"\0", off)
        name = b[off:end].decode()
        off = end + 1
        tbl, att, oid, sz, mod, fmt = struct.unpack("!ihihih", b[off:off + 18])
        off += 18
        cols.append((name, oid, fmt))
    return cols


def parse_datarow(b):
    n = struct.unpack("!h", b[:2])[0]
    off = 2
    vals = []
    for _ in range(n):
        ln = struct.unpack("!i", b[off:off + 4])[0]
        off += 4
        if ln < 0:
            vals.append(None)
        else:
            vals.append(b[off:off + ln])
            off += ln
    return vals


def pretty(msgs):
    out = []
    for t, b in msgs:
        if t == b"T":
            out.append(("RowDesc", parse_rowdesc(b)))
        elif t == b"D":
            out.append(("DataRow", parse_datarow(b)))
        elif t == b"E":
            out.append(("Error", parse_err(b)))
        elif t == b"N":
            out.append(("Notice", parse_err(b)))
        elif t == b"t":
            n = struct.unpack("!h", b[:2])[0]
            out.append(("ParamDesc", list(struct.unpack("!" + "i" * n, b[2:]))))
        elif t == b"C":
            out.append(("Complete", b[:-1].decode()))
        elif t == b"Z":
            out.append(("Ready", b.decode()))
        else:
            out.append((t.decode(), b))
    return out
