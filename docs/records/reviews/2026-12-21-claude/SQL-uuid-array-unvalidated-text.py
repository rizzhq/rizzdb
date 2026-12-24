#!/usr/bin/env python3
"""SQL: a text-typed bind parameter stores a non-UUID in a uuid column; drivers then fail to decode.

Run SQL-uuid-array-unvalidated-text.sql first (creates table uq). Needs psycopg.
Usage: SQL-uuid-array-unvalidated-text.py [port]   (server user u / password pw)
"""
import sys
import psycopg

port = int(sys.argv[1]) if len(sys.argv) > 1 else 55400
conn = psycopg.connect(f"host=127.0.0.1 port={port} user=u password=pw dbname=postgres", autocommit=True)
cur = conn.cursor()
# What pgjdbc setString() / a `$1::text` parameter does: the value arrives typed text.
cur.execute("INSERT INTO uq (id, note) VALUES (%s::text, 'typed text parameter')", ("ZZZ-not-a-uuid",))
print("insert:", cur.statusmessage)
for binary in (False, True):
    try:
        cur.execute("SELECT id FROM uq ORDER BY note", binary=binary)
        print("binary" if binary else "text", "->", cur.fetchall())
    except Exception as e:  # noqa: BLE001
        print("binary" if binary else "text", "-> client failed:", type(e).__name__, e)
