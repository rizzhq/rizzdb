"""Re-Parse of an existing named statement: PostgreSQL errors 42P05; RizzDB silently replaces it."""
from pgw import *
c = Conn()
c.send(P("dup", "SELECT 1") + S); print(pretty(c.until_ready()))
c.send(P("dup", "SELECT 'x', 2") + S); print(pretty(c.until_ready()))
c.send(B("", "dup") + E("") + S); print(pretty(c.until_ready()))
