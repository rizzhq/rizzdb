# minimal raw pgwire v3 client (cleartext auth)
import socket, struct
class W:
    def __init__(s, port=55430, user="u", pw="p", db="postgres"):
        s.k=socket.create_connection(("127.0.0.1", port)); s.buf=b""
        body=struct.pack("!i",196608)+b"user\0"+user.encode()+b"\0database\0"+db.encode()+b"\0\0"
        s.k.sendall(struct.pack("!i",len(body)+4)+body)
        while True:
            t,b=s.recv()
            if t==b'R' and struct.unpack("!i",b[:4])[0]==3: s.send(b'p', pw.encode()+b"\0")
            if t==b'Z': break
            if t==b'E': raise Exception(b)
    def send(s,t,b): s.k.sendall(t+struct.pack("!i",len(b)+4)+b)
    def recv(s):
        while len(s.buf)<5 or len(s.buf)<1+struct.unpack("!i",s.buf[1:5])[0]:
            d=s.k.recv(65536)
            if not d: raise EOFError("closed")
            s.buf+=d
        n=struct.unpack("!i",s.buf[1:5])[0]; t=s.buf[:1]; b=s.buf[5:1+n]; s.buf=s.buf[1+n:]; return t,b
    def parse(s,name,sql,oids=()): s.send(b'P', name.encode()+b"\0"+sql.encode()+b"\0"+struct.pack("!h",len(oids))+b"".join(struct.pack("!i",o) for o in oids))
    def bind(s,portal,name,params=(),pfmts=(),rfmts=()):
        b=portal.encode()+b"\0"+name.encode()+b"\0"+struct.pack("!h",len(pfmts))+b"".join(struct.pack("!h",f) for f in pfmts)
        b+=struct.pack("!h",len(params))
        for p in params: b+= struct.pack("!i",-1) if p is None else struct.pack("!i",len(p))+p
        b+=struct.pack("!h",len(rfmts))+b"".join(struct.pack("!h",f) for f in rfmts); s.send(b'B', b)
    def describe(s,kind,name): s.send(b'D', kind+name.encode()+b"\0")
    def execute(s,portal,maxrows=0): s.send(b'E', portal.encode()+b"\0"+struct.pack("!i",maxrows))
    def sync(s): s.send(b'S', b"")
    def flush(s): s.send(b'H', b"")
    def query(s,sql): s.send(b'Q', sql.encode()+b"\0")
    def until_ready(s, verbose=True):
        out=[]
        while True:
            t,b=s.recv(); out.append((t,b))
            if verbose: print("  <", t, decode(t,b))
            if t==b'Z': return out
def decode(t,b):
    if t==b'T':
        n=struct.unpack("!h",b[:2])[0]; off=2; cols=[]
        for _ in range(n):
            e=b.index(b"\0",off); name=b[off:e].decode(); off=e+1
            tab,att,oid,sz,mod,fmt=struct.unpack("!ihihih",b[off:off+18]); off+=18; cols.append((name,oid,fmt))
        return cols
    if t==b'D':
        n=struct.unpack("!h",b[:2])[0]; off=2; vals=[]
        for _ in range(n):
            l=struct.unpack("!i",b[off:off+4])[0]; off+=4
            if l<0: vals.append(None)
            else: vals.append(b[off:off+l]); off+=l
        return vals
    if t in (b'E', b'N'): return b.replace(b"\0"," ".encode())[:200]
    return b[:80]
