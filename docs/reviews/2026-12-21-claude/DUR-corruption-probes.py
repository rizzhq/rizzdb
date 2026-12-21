#!/usr/bin/env python3
"""DUR-corruption-probes.py -- on-disk corruption probes on a stopped data directory.

Builds a base directory (300 acknowledged single-row commits, CHECKPOINT, 300 more acknowledged
single-row commits, SIGKILL), then for every probe copies the base, damages one file, and records

  * `rizzdb-server verify --data <copy>`  (exit code + last lines),
  * whether the server starts on the copy, and what `SELECT count(*), sum(id), max(id) FROM t`
    returns (expected for an undamaged directory: 600 rows, sum 179700, max 599).

A probe is classified
  LOUD        the server refuses to start (or the query fails) and/or verify exits non-zero,
  REPAIRED    the server starts and serves all 600 rows,
  SILENT-LOSS the server starts, verify passes on the recovered directory, rows are missing
              and nothing was reported on stdout/stderr.

Usage:
  python3 DUR-corruption-probes.py --server target/release/rizzdb-server --dir /tmp/x/corr \
      --port 55110 [--out result.json]
"""
import argparse
import glob
import json
import os
import shutil
import signal
import socket
import struct
import subprocess
import sys
import time

import psycopg

EXPECT = (600, sum(range(600)), 599)


def connect(port):
    return psycopg.connect(
        f"host=127.0.0.1 port={port} user=rizzdb dbname=rizzdb connect_timeout=5", autocommit=True
    )


def start(server, d, port, log):
    proc = subprocess.Popen(
        [server, "--data", d, "--listen", f"127.0.0.1:{port}", "--allow-maintenance"],
        stdout=log,
        stderr=subprocess.STDOUT,
    )
    t0 = time.time()
    while time.time() - t0 < 60:
        if proc.poll() is not None:
            return proc, False
        try:
            with socket.create_connection(("127.0.0.1", port), timeout=0.2):
                return proc, True
        except OSError:
            time.sleep(0.05)
    return proc, False


def kill(proc):
    if proc.poll() is None:
        os.kill(proc.pid, signal.SIGKILL)
    proc.wait()


def frames(path):
    """[(frame_offset, payload_len, kind)] by a length walk (28-byte header, 16-byte frame header)."""
    data = open(path, "rb").read()
    out, pos = [], 28
    while pos + 16 <= len(data):
        (ln,) = struct.unpack_from("<I", data, pos)
        if ln == 0 or pos + 16 + ln > len(data):
            break
        out.append((pos, ln, data[pos + 17]))
        pos += 16 + ln
    return out


def flip(path, off):
    with open(path, "r+b") as f:
        f.seek(off)
        b = f.read(1)
        f.seek(off)
        f.write(bytes([b[0] ^ 0x40]))


def zero(path, off, n):
    with open(path, "r+b") as f:
        f.seek(off)
        f.write(b"\0" * n)


def newest(d, pattern):
    return sorted(glob.glob(os.path.join(d, pattern)))[-1]


def largest(d, pattern):
    return max(glob.glob(os.path.join(d, pattern)), key=os.path.getsize)


def tail_segment(d):
    """The WAL segment with the most frames (the acknowledged post-checkpoint tail)."""
    return max(glob.glob(os.path.join(d, "wal-0*.log")), key=lambda p: len(frames(p)))


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--server", required=True)
    ap.add_argument("--dir", required=True)
    ap.add_argument("--port", type=int, default=55110)
    ap.add_argument("--storage", default="row")
    ap.add_argument("--out")
    a = ap.parse_args()
    shutil.rmtree(a.dir, ignore_errors=True)
    os.makedirs(a.dir)
    base = os.path.join(a.dir, "base")
    log = open(os.path.join(a.dir, "server.log"), "w")

    proc, up = start(a.server, base, a.port, log)
    assert up, "base server did not start"
    c = connect(a.port)
    c.execute(f"CREATE TABLE t (id INT PRIMARY KEY, v TEXT NOT NULL) WITH (storage = '{a.storage}')")
    for i in range(300):
        c.execute("INSERT INTO t VALUES (%s, %s)", (i, f"row-{i:04d}-" + "x" * 100))
    c.execute("CHECKPOINT")
    for i in range(300, 600):
        c.execute("INSERT INTO t VALUES (%s, %s)", (i, f"row-{i:04d}-" + "y" * 100))
    assert c.execute("SELECT count(*), sum(id), max(id) FROM t").fetchone() == EXPECT
    kill(proc)  # every commit above was acknowledged (Durability::Sync)
    layout = sorted((os.path.basename(p), os.path.getsize(p)) for p in glob.glob(base + "/*"))
    seg = os.path.basename(tail_segment(base))
    fr = frames(os.path.join(base, seg))
    result = {"layout": layout, "tail_segment": seg, "tail_frames": len(fr), "probes": {}}

    def seg_of(d):
        return os.path.join(d, seg)

    def p_wal_flip_mid(d):
        off, ln, _ = fr[len(fr) // 2]
        flip(seg_of(d), off + 16 + ln // 2)
        return f"flip 1 bit in the payload of frame {len(fr) // 2}/{len(fr)} of {seg}"

    def p_wal_flip_last(d):
        off, ln, _ = fr[-1]
        flip(seg_of(d), off + 16 + ln // 2)
        return f"flip 1 bit in the payload of the LAST frame of {seg}"

    def p_wal_flip_len_mid(d):
        off, _, _ = fr[len(fr) // 2]
        flip(seg_of(d), off + 1)
        return f"flip 1 bit in the length field of frame {len(fr) // 2}/{len(fr)}"

    def p_wal_zero_mid_frame(d):
        off, ln, _ = fr[len(fr) // 2]
        zero(seg_of(d), off, 16 + ln)
        return f"zero-fill frame {len(fr) // 2}/{len(fr)} (valid frames follow)"

    def p_wal_zero_from_mid(d):
        off, _, _ = fr[len(fr) // 2]
        zero(seg_of(d), off, os.path.getsize(seg_of(d)) - off)
        return f"zero-fill from frame {len(fr) // 2}/{len(fr)} to the end (half the acknowledged tail)"

    def p_wal_truncate_mid(d):
        off, ln, _ = fr[len(fr) // 2]
        os.truncate(seg_of(d), off + 16 + ln // 2)
        return f"truncate {seg} inside frame {len(fr) // 2}/{len(fr)}"

    def p_wal_header_flip(d):
        flip(seg_of(d), 10)
        return f"flip 1 bit in the header of {seg}"

    def p_wal_delete_tail_segment(d):
        os.remove(seg_of(d))
        return f"delete {seg} (the whole acknowledged post-checkpoint tail)"

    def p_manifest_truncate(d):
        m = newest(d, "MANIFEST-*")
        os.truncate(m, os.path.getsize(m) // 2)
        return f"truncate {os.path.basename(m)} to half"

    def p_manifest_flip(d):
        m = newest(d, "MANIFEST-*")
        flip(m, os.path.getsize(m) // 2)
        return f"flip 1 bit in the middle of {os.path.basename(m)}"

    def p_manifest_delete(d):
        for m in glob.glob(os.path.join(d, "MANIFEST-*")):
            os.remove(m)
        return "delete every MANIFEST-*"

    def p_run_delete(d):
        r = largest(d, "*.run")
        os.remove(r)
        return f"delete {os.path.basename(r)}"

    def p_run_flip(d):
        r = largest(d, "*.run")
        flip(r, os.path.getsize(r) // 2)
        return f"flip 1 bit in the middle of {os.path.basename(r)} ({os.path.getsize(r)} B)"

    def p_run_truncate(d):
        r = largest(d, "*.run")
        os.truncate(r, os.path.getsize(r) // 2)
        return f"truncate {os.path.basename(r)} to half"

    def p_sys_flip(d):
        r = largest(d, "*.sys")
        flip(r, os.path.getsize(r) // 2)
        return f"flip 1 bit in the middle of {os.path.basename(r)}"

    def p_sys_delete(d):
        r = largest(d, "*.sys")
        os.remove(r)
        return f"delete {os.path.basename(r)}"

    probes = [
        ("control", lambda d: "no damage"),
        ("wal_flip_mid", p_wal_flip_mid),
        ("wal_flip_len_mid", p_wal_flip_len_mid),
        ("wal_zero_mid_frame", p_wal_zero_mid_frame),
        ("wal_header_flip", p_wal_header_flip),
        ("wal_flip_last", p_wal_flip_last),
        ("wal_truncate_mid", p_wal_truncate_mid),
        ("wal_zero_from_mid", p_wal_zero_from_mid),
        ("wal_delete_tail_segment", p_wal_delete_tail_segment),
        ("manifest_truncate", p_manifest_truncate),
        ("manifest_flip", p_manifest_flip),
        ("manifest_delete", p_manifest_delete),
        ("run_delete", p_run_delete),
        ("run_flip", p_run_flip),
        ("run_truncate", p_run_truncate),
        ("sys_flip", p_sys_flip),
        ("sys_delete", p_sys_delete),
    ]
    for name, damage in probes:
        d = os.path.join(a.dir, name)
        r = {}
        # verify on the damaged directory (verify opens the database, i.e. runs recovery) ...
        shutil.copytree(base, d + ".v")
        try:
            r["damage"] = damage(d + ".v")
        except (ValueError, IndexError) as e:
            result["probes"][name] = {"skipped": repr(e)}
            continue
        v = subprocess.run([a.server, "verify", "--data", d + ".v", "--storage", a.storage],
                           capture_output=True, text=True, timeout=300)
        r["verify_rc"] = v.returncode
        r["verify_tail"] = (v.stdout + v.stderr).strip().splitlines()[-3:]
        # ... and a plain server start on a second damaged copy.
        shutil.copytree(base, d)
        damage(d)
        plog_path = os.path.join(a.dir, name + ".log")
        with open(plog_path, "w") as plog:
            proc, up = start(a.server, d, a.port, plog)
            r["server_started"] = up
            if up:
                try:
                    cn = connect(a.port)
                    r["select"] = list(cn.execute("SELECT count(*), sum(id), max(id) FROM t").fetchone())
                    try:
                        r["point_250"] = cn.execute("SELECT v FROM t WHERE id = 250").fetchone()[0][:8]
                    except Exception as e:  # noqa: BLE001
                        r["point_250"] = f"ERROR {type(e).__name__}: {str(e)[:200]}"
                    cn.close()
                except Exception as e:  # noqa: BLE001
                    r["select"] = f"ERROR {type(e).__name__}: {str(e)[:300]}"
            kill(proc)
        r["server_log_tail"] = [l[:300] for l in open(plog_path).read().strip().splitlines()[-4:]]
        if up and isinstance(r.get("select"), list):
            v2 = subprocess.run([a.server, "verify", "--data", d, "--storage", a.storage],
                                capture_output=True, text=True, timeout=300)
            r["verify_after_start_rc"] = v2.returncode
            r["lost_files"] = sorted(os.path.basename(p) for p in glob.glob(d + "/lost-*"))
        sel = r.get("select")
        if not up or not isinstance(sel, list):
            r["class"] = "LOUD"
        elif tuple(sel) == EXPECT:
            r["class"] = "REPAIRED" if name != "control" else "OK"
            if r["verify_rc"] != 0:
                r["class"] += " (verify reported it)"
        else:
            reported = r["verify_rc"] != 0 or r.get("verify_after_start_rc") != 0 or r.get("lost_files") \
                or any("lost" in l.lower() or "corrupt" in l.lower() or "truncat" in l.lower()
                       for l in r["server_log_tail"])
            r["class"] = "LOSS-REPORTED" if reported else "SILENT-LOSS"
        result["probes"][name] = r
        print(f"{name:26s} {r['class']:28s} verify_rc={r['verify_rc']} started={up} select={sel}", flush=True)
    if a.out:
        with open(a.out, "w") as f:
            json.dump(result, f, indent=1)
    return 0


if __name__ == "__main__":
    sys.exit(main())
