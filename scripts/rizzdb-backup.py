#!/usr/bin/env python3
"""Object-storage backup, cold bootstrap/restore, and smoke-test CLI for rizzdb-server.

Supports GCS (`gs://bucket/prefix`), S3 (`s3://bucket/prefix`), and local mirror (`file:///path`)
backends using only the Python standard library (plus `gcloud storage` / `aws s3` for cloud URIs).
"""

from __future__ import annotations

import argparse
import base64
import datetime as dt
import hashlib
import hmac
import os
import secrets
import shutil
import socket
import ssl
import struct
import subprocess
import sys
import tarfile
import tempfile
from pathlib import Path


def _read_exact(sock: socket.socket, n: int) -> bytes:
    buf = bytearray()
    while len(buf) < n:
        chunk = sock.recv(n - len(buf))
        if not chunk:
            raise EOFError("unexpected EOF from rizzdb-server")
        buf.extend(chunk)
    return bytes(buf)


def _read_frame(sock: socket.socket) -> tuple[bytes, bytes]:
    tag = _read_exact(sock, 1)
    (length,) = struct.unpack("!i", _read_exact(sock, 4))
    body = _read_exact(sock, length - 4)
    return tag, body


def _send_frame(sock: socket.socket, tag: bytes, body: bytes) -> None:
    sock.sendall(tag + struct.pack("!i", len(body) + 4) + body)


def _scram_hi(password: bytes, salt: bytes, iterations: int) -> bytes:
    return hashlib.pbkdf2_hmac("sha256", password, salt, iterations)


def _parse_pg_error(body: bytes) -> str:
    fields: dict[str, str] = {}
    i = 0
    while i < len(body) and body[i] != 0:
        code = chr(body[i])
        end = body.index(0, i + 1)
        fields[code] = body[i + 1 : end].decode("utf-8", errors="replace")
        i = end + 1
    return f"{fields.get('C', '?')}: {fields.get('M', 'unknown error')}"


def _pg_connect(
    host: str,
    port: int,
    user: str,
    password: str | None,
    use_tls: bool,
    ca_file: str | None,
) -> socket.socket:
    sock: socket.socket = socket.create_connection((host, port), timeout=30.0)
    if use_tls:
        sock.sendall(struct.pack("!ii", 8, 80877103))
        if _read_exact(sock, 1) != b"S":
            sock.close()
            raise RuntimeError("rizzdb-server declined TLS upgrade")
        ctx = ssl.create_default_context(cafile=ca_file)
        if ca_file is None:
            ctx.check_hostname = False
            ctx.verify_mode = ssl.CERT_NONE
        sock = ctx.wrap_socket(sock, server_hostname=host)

    payload = (
        struct.pack("!i", 196608)
        + b"user\x00"
        + user.encode("utf-8")
        + b"\x00database\x00rizzdb\x00\x00"
    )
    sock.sendall(struct.pack("!i", len(payload) + 4) + payload)

    client_nonce = base64.b64encode(secrets.token_bytes(18)).decode("ascii")
    client_first_bare = f"n=,r={client_nonce}"
    expected_server_sig: bytes | None = None

    while True:
        tag, body = _read_frame(sock)
        if tag == b"R":
            (code,) = struct.unpack("!i", body[:4])
            if code == 0:
                continue
            if code == 3:
                pw = (password or "").encode("utf-8") + b"\x00"
                _send_frame(sock, b"p", pw)
            elif code == 10:
                cfirst = f"n,,{client_first_bare}".encode("ascii")
                init = b"SCRAM-SHA-256\x00" + struct.pack("!i", len(cfirst)) + cfirst
                _send_frame(sock, b"p", init)
            elif code == 11:
                sfirst = body[4:].decode("utf-8")
                attrs = dict(p.split("=", 1) for p in sfirst.split(","))
                full_nonce = attrs["r"]
                salt = base64.b64decode(attrs["s"])
                iters = int(attrs["i"])
                salted = _scram_hi((password or "").encode("utf-8"), salt, iters)
                client_key = hmac.new(salted, b"Client Key", hashlib.sha256).digest()
                stored_key = hashlib.sha256(client_key).digest()
                without_proof = f"c=biws,r={full_nonce}"
                auth_msg = f"{client_first_bare},{sfirst},{without_proof}".encode()
                client_sig = hmac.new(stored_key, auth_msg, hashlib.sha256).digest()
                proof = bytes(a ^ b for a, b in zip(client_key, client_sig, strict=True))
                server_key = hmac.new(salted, b"Server Key", hashlib.sha256).digest()
                expected_server_sig = hmac.new(server_key, auth_msg, hashlib.sha256).digest()
                cfinal = f"{without_proof},p={base64.b64encode(proof).decode('ascii')}"
                _send_frame(sock, b"p", cfinal.encode("ascii"))
            elif code == 12:
                sfinal = body[4:].decode("utf-8")
                got = base64.b64decode(sfinal.removeprefix("v="))
                if expected_server_sig is None or not hmac.compare_digest(got, expected_server_sig):
                    raise RuntimeError("SCRAM-SHA-256 server signature mismatch")
            else:
                raise RuntimeError(f"unsupported pgwire auth code {code}")
        elif tag == b"E":
            sock.close()
            raise RuntimeError(f"pgwire auth error: {_parse_pg_error(body)}")
        elif tag == b"Z":
            return sock


def _pg_simple_query(sock: socket.socket, sql: str) -> list[list[str | None]]:
    _send_frame(sock, b"Q", sql.encode("utf-8") + b"\x00")
    rows: list[list[str | None]] = []
    err: str | None = None
    while True:
        tag, body = _read_frame(sock)
        if tag == b"D":
            (ncols,) = struct.unpack("!h", body[:2])
            off = 2
            row: list[str | None] = []
            for _ in range(ncols):
                (flen,) = struct.unpack("!i", body[off : off + 4])
                off += 4
                if flen < 0:
                    row.append(None)
                else:
                    row.append(body[off : off + flen].decode("utf-8", errors="replace"))
                    off += flen
            rows.append(row)
        elif tag == b"E":
            err = _parse_pg_error(body)
        elif tag == b"Z":
            break
    if err is not None:
        raise RuntimeError(f"SQL failed ({sql}): {err}")
    return rows


def _upload(local_path: Path, dest_uri: str) -> None:
    if dest_uri.startswith("gs://"):
        subprocess.run(["gcloud", "storage", "cp", str(local_path), dest_uri], check=True)
    elif dest_uri.startswith("s3://"):
        subprocess.run(["aws", "s3", "cp", str(local_path), dest_uri], check=True)
    elif dest_uri.startswith("file://"):
        dst = Path(dest_uri.removeprefix("file://"))
        dst.parent.mkdir(parents=True, exist_ok=True)
        tmp = dst.with_suffix(dst.suffix + ".tmp")
        shutil.copy2(local_path, tmp)
        os.replace(tmp, dst)
    else:
        raise ValueError(f"unsupported URI scheme (expected gs://, s3://, or file://): {dest_uri}")


def _download(src_uri: str, local_path: Path) -> None:
    if src_uri.startswith("gs://"):
        subprocess.run(["gcloud", "storage", "cp", src_uri, str(local_path)], check=True)
    elif src_uri.startswith("s3://"):
        subprocess.run(["aws", "s3", "cp", src_uri, str(local_path)], check=True)
    elif src_uri.startswith("file://"):
        shutil.copy2(Path(src_uri.removeprefix("file://")), local_path)
    else:
        raise ValueError(f"unsupported URI scheme (expected gs://, s3://, or file://): {src_uri}")


def _verify_data(server_bin: str, data_dir: Path) -> None:
    subprocess.run([server_bin, "verify", "--data", str(data_dir)], check=True)


def cmd_backup(args: argparse.Namespace) -> int:
    stamp = dt.datetime.now(dt.timezone.utc).strftime("%Y%m%dT%H%M%SZ")
    backup_name = f"rizzdb-backup-{stamp}"
    staging_root = Path(args.staging_root)
    staging_dir = staging_root / backup_name
    if staging_dir.exists():
        shutil.rmtree(staging_dir)

    password = args.password or os.environ.get("RIZZDB_PASSWORD")
    sock = _pg_connect(args.host, args.port, args.user, password, args.tls, args.ca_file)
    try:
        escaped = backup_name.replace("'", "''")
        _pg_simple_query(sock, f"BACKUP TO '{escaped}'")
    finally:
        try:
            _send_frame(sock, b"X", b"")
        except OSError:
            pass
        sock.close()

    if not args.skip_verify:
        _verify_data(args.server_bin, staging_dir)

    with tempfile.TemporaryDirectory() as tmp:
        archive_name = f"{backup_name}.tar.gz"
        archive_path = Path(tmp) / archive_name
        with tarfile.open(archive_path, "w:gz") as tar:
            for item in sorted(staging_dir.rglob("*")):
                tar.add(item, arcname=item.relative_to(staging_dir))
        prefix = args.uri.rstrip("/")
        _upload(archive_path, f"{prefix}/{archive_name}")
        latest_file = Path(tmp) / "LATEST"
        latest_file.write_text(f"{archive_name}\n", encoding="utf-8")
        _upload(latest_file, f"{prefix}/LATEST")

    if not args.keep_staging:
        shutil.rmtree(staging_dir, ignore_errors=True)
    print(f"backup ok: {args.uri.rstrip('/')}/{backup_name}.tar.gz")
    return 0


def cmd_restore(args: argparse.Namespace) -> int:
    target = Path(args.target_dir)
    if target.exists() and any(target.iterdir()):
        if not args.force:
            print(f"restore skipped: {target} is non-empty (pass --force to overwrite)")
            return 0
        shutil.rmtree(target)
    target.mkdir(parents=True, exist_ok=True)

    uri = args.uri.rstrip("/")
    with tempfile.TemporaryDirectory() as tmp:
        tmp_path = Path(tmp)
        if uri.endswith(".tar.gz"):
            archive_uri = uri
        else:
            latest = tmp_path / "LATEST"
            _download(f"{uri}/LATEST", latest)
            archive_name = latest.read_text(encoding="utf-8").strip()
            archive_uri = f"{uri}/{archive_name}"
        archive_local = tmp_path / "backup.tar.gz"
        _download(archive_uri, archive_local)
        with tarfile.open(archive_local, "r:gz") as tar:
            tar.extractall(target, filter="data")

    if not args.skip_verify:
        _verify_data(args.server_bin, target)
    print(f"restore ok: {target}")
    return 0


def cmd_smoke(args: argparse.Namespace) -> int:
    """End-to-end backup -> wipe -> cold restore -> verify -> query zero-data-loss smoke test."""
    with tempfile.TemporaryDirectory(prefix="rizzdb-backup-smoke-") as tmp:
        root = Path(tmp)
        data1 = root / "node1"
        backups = root / "backups"
        bucket = root / "bucket"
        data2 = root / "node2"
        data1.mkdir()
        backups.mkdir()
        bucket.mkdir()

        # Find a free loopback port.
        with socket.socket() as s:
            s.bind(("127.0.0.1", 0))
            port1 = s.getsockname()[1]
        with socket.socket() as s:
            s.bind(("127.0.0.1", 0))
            port2 = s.getsockname()[1]

        env = os.environ.copy()
        env["RIZZDB_PASSWORD"] = "smoke-secret"
        p1 = subprocess.Popen(
            [
                args.server_bin,
                "--data",
                str(data1),
                "--listen",
                f"127.0.0.1:{port1}",
                "--user",
                "admin",
                "--backup-root",
                str(backups),
                "--allow-maintenance",
            ],
            env=env,
        )
        try:
            # Wait for node1 to accept connections.
            sock = None
            for _ in range(100):
                try:
                    sock = _pg_connect("127.0.0.1", port1, "admin", "smoke-secret", False, None)
                    break
                except OSError:
                    import time

                    time.sleep(0.05)
            if sock is None:
                raise RuntimeError("node1 failed to start")
            _pg_simple_query(
                sock, "CREATE TABLE ledger (id BIGINT PRIMARY KEY, note TEXT NOT NULL)"
            )
            _pg_simple_query(
                sock,
                "INSERT INTO ledger VALUES (1, 'alpha'), (2, 'beta'), (3, 'gamma')",
            )
            _send_frame(sock, b"X", b"")
            sock.close()

            b_args = argparse.Namespace(
                host="127.0.0.1",
                port=port1,
                user="admin",
                password="smoke-secret",
                tls=False,
                ca_file=None,
                staging_root=str(backups),
                uri=f"file://{bucket}",
                server_bin=args.server_bin,
                skip_verify=False,
                keep_staging=False,
            )
            cmd_backup(b_args)
        finally:
            p1.terminate()
            p1.wait(timeout=15)

        # Cold restore onto fresh node2 and verify zero data loss.
        r_args = argparse.Namespace(
            uri=f"file://{bucket}",
            target_dir=str(data2),
            server_bin=args.server_bin,
            skip_verify=False,
            force=True,
        )
        cmd_restore(r_args)

        p2 = subprocess.Popen(
            [
                args.server_bin,
                "--data",
                str(data2),
                "--listen",
                f"127.0.0.1:{port2}",
                "--user",
                "admin",
            ],
            env=env,
        )
        try:
            sock2 = None
            for _ in range(100):
                try:
                    sock2 = _pg_connect("127.0.0.1", port2, "admin", "smoke-secret", False, None)
                    break
                except OSError:
                    import time

                    time.sleep(0.05)
            if sock2 is None:
                raise RuntimeError("node2 failed to start")
            rows = _pg_simple_query(sock2, "SELECT id, note FROM ledger ORDER BY id ASC")
            expected = [["1", "alpha"], ["2", "beta"], ["3", "gamma"]]
            if rows != expected:
                raise RuntimeError(f"restored rows mismatch: got {rows!r}, expected {expected!r}")
            _send_frame(sock2, b"X", b"")
            sock2.close()
        finally:
            p2.terminate()
            p2.wait(timeout=15)

        _verify_data(args.server_bin, data2)
        print("backup/restore smoke ok: 3/3 rows verified with zero data loss")
        return 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--server-bin",
        default=os.environ.get("RIZZDB_SERVER_BIN", "rizzdb-server"),
        help="Path to rizzdb-server binary (default: rizzdb-server on PATH)",
    )
    sub = parser.add_subparsers(dest="cmd", required=True)

    p_bak = sub.add_parser("backup", help="Trigger online BACKUP TO, verify, and upload archive")
    p_bak.add_argument("--host", default="127.0.0.1")
    p_bak.add_argument("--port", type=int, default=5432)
    p_bak.add_argument("--user", default="rizzdb")
    p_bak.add_argument("--password", default=None)
    p_bak.add_argument("--tls", action="store_true")
    p_bak.add_argument("--ca-file", default=None)
    p_bak.add_argument("--staging-root", required=True, help="Directory matching --backup-root")
    p_bak.add_argument("--uri", required=True, help="Destination prefix (gs://, s3://, file://)")
    p_bak.add_argument("--skip-verify", action="store_true")
    p_bak.add_argument("--keep-staging", action="store_true")
    p_bak.set_defaults(func=cmd_backup)

    p_res = sub.add_parser("restore", help="Cold-bootstrap a data directory from object storage")
    p_res.add_argument("--uri", required=True, help="Bucket prefix or explicit .tar.gz URI")
    p_res.add_argument("--target-dir", required=True, help="Target rizzdb-server --data directory")
    p_res.add_argument("--skip-verify", action="store_true")
    p_res.add_argument("--force", action="store_true", help="Overwrite non-empty target dir")
    p_res.set_defaults(func=cmd_restore)

    p_smk = sub.add_parser("smoke", help="Run local end-to-end backup & cold-restore smoke test")
    p_smk.set_defaults(func=cmd_smoke)

    args = parser.parse_args()
    return int(args.func(args))


if __name__ == "__main__":
    sys.exit(main())
