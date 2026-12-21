#!/usr/bin/env python3
"""QA reproducer: blind spots of the live-PostgreSQL differential comparator.

Runs `compare_query_outcome` from scripts/verify-pg-compat.py (no servers needed) on pairs of
outcomes that differ in ways a PostgreSQL client would notice. `None` means "agree" (test passes).
Run from the repository root: python3 docs/reviews/2026-12-21-claude/QA_comparator_blind_spots.py
"""
import decimal
import importlib.util
import pathlib
import sys

root = pathlib.Path(__file__).resolve().parents[3]
sys.path.insert(0, str(root / "scripts"))
spec = importlib.util.spec_from_file_location("vpc", root / "scripts" / "verify-pg-compat.py")
vpc = importlib.util.module_from_spec(spec)
sys.modules["vpc"] = vpc
spec.loader.exec_module(vpc)
cmp = vpc.compare_query_outcome

cases = [
    ("int 1 vs float 1.0 (type differs)", ("OK", [(1,)]), ("OK", [(1.0,)])),
    ("numeric 150.0000000000000000 vs float 150.0 (AVG(int) class, DIFF-12)",
     ("OK", [(decimal.Decimal("150.0000000000000000"),)]), ("OK", [(150.0,)])),
    ("float 1e-10 vs float 4e-10 (absolute rounding to 9 digits)", ("OK", [(1e-10,)]), ("OK", [(4e-10,)])),
    ("DML: both succeed, affected-row counts never compared (UPDATE 3 vs UPDATE 0)",
     ("OK", None), ("OK", None)),
    ("both fail, different SQLSTATE (23505 vs 0A000 unsupported), default check_sqlstate=False",
     ("ERR", ("23505", "duplicate key")), ("ERR", ("0A000", "not supported"))),
    ("both fail: PG semantic error vs RizzDB parse error",
     ("ERR", ("22012", "division by zero")), ("ERR", ("42601", "syntax error"))),
]
for label, pg, rz in cases:
    print(f"{label}: {'PASS (difference invisible)' if cmp(pg, rz) is None else 'FAIL (detected)'}")
