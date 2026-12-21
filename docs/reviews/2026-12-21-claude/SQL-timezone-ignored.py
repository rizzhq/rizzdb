#!/usr/bin/env python3
"""SQL: `SET timezone` / startup TimeZone is accepted and reported back but never applied.

The server answers SET, SHOW and ParameterStatus with the requested zone, yet every
timestamptz conversion keeps using UTC. PostgreSQL interprets zone-less input in the session zone.
Usage: SQL-timezone-ignored.py [port]   (server user u / password pw; needs psycopg)
"""
import sys
import datetime as dt
import psycopg

port = int(sys.argv[1]) if len(sys.argv) > 1 else 55400
conn = psycopg.connect(f"host=127.0.0.1 port={port} user=u password=pw dbname=postgres",
                       autocommit=True)
cur = conn.cursor()
cur.execute("SET timezone = 'Europe/Prague'")   # what Django/Rails/pgjdbc-style clients send
print("SET ->", cur.statusmessage)
print("ParameterStatus TimeZone:", conn.info.parameter_status("TimeZone"))
cur.execute("SHOW timezone"); print("SHOW timezone           :", cur.fetchone()[0])
cur.execute("SELECT current_setting('timezone')"); print("current_setting         :", cur.fetchone()[0])
cur.execute("DROP TABLE IF EXISTS tzt"); cur.execute("CREATE TABLE tzt (id int PRIMARY KEY, at timestamptz)")
# 1. zone-less literal: PostgreSQL stores 2024-07-01 10:00:00 UTC (noon in Prague, CEST = UTC+2)
cur.execute("INSERT INTO tzt VALUES (1, '2024-07-01 12:00:00')")
# 2. naive datetime parameter (psycopg sends it as `timestamp`): same instant expected
cur.execute("INSERT INTO tzt VALUES (2, %s)", (dt.datetime(2024, 7, 1, 12, 0, 0),))
cur.execute("SELECT id, at, at::text, extract(hour FROM at), at::date, date_trunc('day', at)::text FROM tzt ORDER BY id")
for r in cur.fetchall():
    print(r)
print("PostgreSQL: at = 2024-07-01 12:00:00+02:00, text '2024-07-01 12:00:00+02', hour 12")
cur.execute("SELECT (TIMESTAMPTZ '2024-07-01 23:30:00+00')::date, extract(hour FROM TIMESTAMPTZ '2024-07-01 23:30:00+00')")
print("23:30Z ::date, hour ->", cur.fetchone(), " PostgreSQL (Europe/Prague): 2024-07-02, 1")
