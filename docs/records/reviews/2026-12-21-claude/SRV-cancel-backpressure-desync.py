#!/usr/bin/env python3
"""CancelRequest while the server is blocked sending rows corrupts the wire stream (frame desync).

Mechanism (crates/rizzdb-server/src/wire.rs):
  * `ClientStream::write` flushes its 16 KiB `write_buf` through `write_all_checked`; whatever the
    outcome it then does `self.write_buf.clear()`.
  * When the socket send blocks for one 100 ms tick and the session's cancel flag is set,
    `check_write_abort` returns `io::ErrorKind::Interrupted` ("statement cancelled during write").
  * `write_msg` uses `std::io::Write::write_all`, which *retries* on `ErrorKind::Interrupted`.
    The retry finds an empty `write_buf`, so the unsent remainder of the previous 16 KiB buffer is
    silently dropped and the row stream continues from the middle of nowhere.
  * The row loop then notices the cancel at the next frame boundary and sends
    ErrorResponse(57014) + ReadyForQuery as if the session were intact.

Result: the client receives a truncated DataRow followed by bytes of later frames. The server keeps
the session open and "ready"; the client is out of protocol sync.

Usage: SRV-cancel-backpressure-desync.py <server-binary> <workdir> [--port 55531] [--trials 5]
Raw sockets only for part 1; part 2 (what libpq makes of it) runs when `psycopg` is importable.
Starts its own server and kills it at the end.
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

def connect(port):
    s = socket.create_connection(("127.0.0.1", port), timeout=10)
    s.sendall(startup({"user": "u", "database": "db"}))
    buf = b""; key = None
    while True:
        while len(buf) >= 5:
            ln = struct.unpack("!i", buf[1:5])[0]
            if len(buf) < 1 + ln: break
            t, b = buf[:1], buf[5:1 + ln]; buf = buf[1 + ln:]
            if t == b"K": key = b
            if t == b"Z": return s, key
        buf += s.recv(65536)

def simple(s, sql):
    s.sendall(q(sql)); buf = b""
    while not buf.endswith(b"Z\0\0\0\5I") and not buf.endswith(b"Z\0\0\0\5T"):
        d = s.recv(65536)
        if not d: break
        buf += d
    return buf

def check_frames(buf):
    """Strict v3 framing + DataRow content check. Returns (rows_ok, problem or None, saw_E, saw_Z)."""
    pos = 0; rows = 0; saw_e = saw_z = False
    while pos + 5 <= len(buf):
        tag = buf[pos:pos + 1]; ln = struct.unpack("!i", buf[pos + 1:pos + 5])[0]
        if tag not in (b"T", b"D", b"C", b"E", b"Z", b"N", b"S") or ln < 4 or ln > (1 << 24):
            return rows, f"offset {pos}: not a message header: {buf[pos:pos + 24]!r}", saw_e, saw_z
        if pos + 1 + ln > len(buf):
            return rows, f"offset {pos}: frame {tag!r} len {ln} runs past end of stream", saw_e, saw_z
        body = buf[pos + 5:pos + 1 + ln]
        if tag == b"D":
            nc = struct.unpack("!h", body[:2])[0]; p = 2; vals = []
            ok = nc == 4
            for _ in range(nc if ok else 0):
                if p + 4 > len(body): ok = False; break
                fl = struct.unpack("!i", body[p:p + 4])[0]; p += 4
                if fl < 0 or p + fl > len(body): ok = False; break
                vals.append(body[p:p + fl]); p += fl
            if ok and p != len(body): ok = False
            if ok and not (vals[1] == b"row " + vals[0] and vals[3] == b"row " + vals[2]):
                return rows, f"offset {pos}: well-framed DataRow with WRONG CONTENT {vals!r}", saw_e, saw_z
            if not ok:
                return rows, f"offset {pos}: malformed DataRow (len {ln}): {body[:70]!r}", saw_e, saw_z
            rows += 1
        elif tag == b"E": saw_e = True
        elif tag == b"Z": saw_z = True
        pos += 1 + ln
    return rows, None, saw_e, saw_z

def raw_trial(port, pause, cancel_after):
    s, key = connect(port)
    s.sendall(q("select * from big a, big b"))
    buf = b""; t0 = time.time()
    while time.time() - t0 < 0.3:
        buf += s.recv(1 << 16)
    def cancel():
        k = socket.create_connection(("127.0.0.1", port), timeout=5)
        k.sendall(struct.pack("!ii", 16, 80877102) + key); k.close()
    if cancel_after is not None: threading.Timer(cancel_after, cancel).start()
    time.sleep(pause)                    # application is busy: nothing is read from the socket
    s.settimeout(1.5)
    while True:
        try:
            d = s.recv(1 << 20)
        except socket.timeout: break
        if not d: buf += b""; break
        buf += d
    rows, problem, saw_e, saw_z = check_frames(buf)
    raw_e = buf.rfind(b"C57014\0") >= 0
    # the server still regards the session as usable:
    s.settimeout(3)
    try:
        s.sendall(q("select 424242")); again = b""
        while b"424242" not in again:
            d = s.recv(65536)
            if not d: break
            again += d
        server_alive = b"424242" in again
    except OSError:
        server_alive = False
    s.close()
    return (f"bytes={len(buf)} rows_ok={rows} framing={'OK' if problem is None else 'BROKEN'} "
            f"parsed E57014/Z={saw_e}/{saw_z} raw-57014-bytes-present={raw_e} "
            f"server-answers-next-query={server_alive}" + (f"\n      {problem}" if problem else ""))

def libpq_trial(port):
    import psycopg
    conn = psycopg.connect(f"postgres://u@127.0.0.1:{port}/db", autocommit=True)
    cur = conn.cursor(); n = 0; wrong = 0; outcome = "completed?!"
    try:
        for row in cur.stream("select * from big a, big b"):
            n += 1
            if row[1] != f"row {row[0]}" or row[3] != f"row {row[2]}": wrong += 1
            if n == 20000:
                threading.Timer(0.3, conn.cancel).start()
                time.sleep(0.8)
    except Exception as e:
        outcome = f"{type(e).__name__}: {' | '.join(str(e).split(chr(10)))[:230]} sqlstate={getattr(e, 'sqlstate', None)}"
    try:
        after = f"usable: {conn.execute('select 1').fetchone()}"
    except Exception as e:
        after = f"NOT usable: {type(e).__name__}: {str(e).strip()[:80]}"
    return f"rows={n} wrong_rows_delivered={wrong} -> {outcome}; connection afterwards {after}"

def main():
    ap = argparse.ArgumentParser(); ap.add_argument("binary"); ap.add_argument("workdir")
    ap.add_argument("--port", type=int, default=55531); ap.add_argument("--trials", type=int, default=5)
    a = ap.parse_args()
    data = os.path.join(a.workdir, "desync-data"); shutil.rmtree(data, ignore_errors=True)
    os.makedirs(a.workdir, exist_ok=True)
    log = open(os.path.join(a.workdir, "desync-server.log"), "w")
    srv = subprocess.Popen([a.binary, "--data", data, "--listen", f"127.0.0.1:{a.port}"], stdout=log, stderr=log)
    try:
        for _ in range(100):
            try: socket.create_connection(("127.0.0.1", a.port), timeout=0.2).close(); break
            except OSError: time.sleep(0.1)
        s, _ = connect(a.port)
        simple(s, "create table big(id int primary key, s text)")
        simple(s, "insert into big select i, 'row ' || i::text from generate_series(1, 3000) as t(i)")
        s.close()
        print("query: select * from big a, big b   (every row must satisfy s = 'row ' || id on both sides)")
        print("control: CancelRequest while the client reads without pause (expect clean 57014 + ReadyForQuery):")
        print("   ", raw_trial(a.port, pause=0.0, cancel_after=0.0))
        print(f"bug: client pauses 0.8s, CancelRequest arrives 0.3s into the pause ({a.trials} trials):")
        for i in range(a.trials):
            print(f"  {i}:", raw_trial(a.port, pause=0.8, cancel_after=0.3))
        try:
            import psycopg  # noqa: F401
            print("libpq/psycopg, cur.stream() + conn.cancel() from a timer thread while the app is busy:")
            for i in range(4):
                box = []
                th = threading.Thread(target=lambda: box.append(libpq_trial(a.port)), daemon=True)
                t0 = time.time(); th.start(); th.join(25)
                print(f"  {i}:", box[0] if box else
                      f"CLIENT HUNG: still blocked inside libpq after {time.time() - t0:.0f}s "
                      "(server idle, waiting for the next query)", flush=True)
        except ImportError:
            print("psycopg not installed: skipped the libpq part")
        log.flush(); print("server log:", open(log.name).read().strip().splitlines())
    finally:
        srv.kill(); srv.wait()
        sys.stdout.flush(); os._exit(0)   # daemon threads may still be blocked in libpq

if __name__ == "__main__":
    main()
