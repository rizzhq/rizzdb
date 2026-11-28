#!/usr/bin/env python3
"""Compares two query results written as CSV, row by row (Phase 30b item 9, spec "Harness and
protocol", "Cross-check").

    compare-results.py [--ordered] LEFT.csv RIGHT.csv

Both files start with a header line; the headers must be equal. Cells compare exactly when
both are integers or when either is not a number (strings, the empty cell); when either is a
float (a decimal point, an exponent, inf or nan), they compare with a relative tolerance of
1e-9 (|a - b| <= 1e-9 * max(|a|, |b|); nan equals nan). Rows compare in file order with
`--ordered` (a query with an ORDER BY), else both sides are sorted first.

Prints `equal: N rows` and exits 0, or prints each difference (at most 20, then their count)
and exits 1. Exits 2 on a usage or file error. The self-test is
`scripts/tests/compare_results_test.py`.
"""

import argparse
import csv
import math
import re
import sys

REL_TOL = 1e-9
SHOWN = 20
INT_RE = re.compile(r"^[+-]?[0-9]+$")
FLOAT_RE = re.compile(
    r"^[+-]?(([0-9]+\.[0-9]*|\.[0-9]+)([eE][+-]?[0-9]+)?|[0-9]+[eE][+-]?[0-9]+|inf|infinity|nan)$",
    re.IGNORECASE,
)


def cell(text):
    """A cell as (kind, value): kind 0 integer, 1 float, 2 string (for sorting and comparing)."""
    if INT_RE.match(text):
        return (0, int(text))
    if FLOAT_RE.match(text):
        return (1, float(text))
    return (2, text)


def sort_key(row):
    # Integers and floats sort together by value (nan last); strings after numbers.
    key = []
    for kind, value in row:
        if kind == 2:
            key.append((2, 0.0, value))
        elif kind == 1 and math.isnan(value):
            key.append((1, math.inf, ""))
        else:
            key.append((0, value, ""))
    return key


def cells_equal(a, b):
    (ka, va), (kb, vb) = a, b
    if ka == 2 or kb == 2:
        return ka == kb and va == vb
    if ka == 0 and kb == 0:
        return va == vb
    fa, fb = float(va), float(vb)
    if math.isnan(fa) or math.isnan(fb):
        return math.isnan(fa) and math.isnan(fb)
    if math.isinf(fa) or math.isinf(fb):
        return fa == fb
    return abs(fa - fb) <= REL_TOL * max(abs(fa), abs(fb))


def read(path):
    with open(path, newline="", encoding="utf-8") as f:
        rows = list(csv.reader(f))
    if not rows:
        raise ValueError(f"{path}: no header line")
    return rows[0], [[cell(c) for c in r] for r in rows[1:]]


def show(row):
    return ",".join(str(v) for _, v in row)


def compare(left, right, ordered):
    """The differences between two (header, rows) results, as text lines."""
    (lh, lrows), (rh, rrows) = left, right
    diffs = []
    if lh != rh:
        diffs.append(f"header: {','.join(lh)} != {','.join(rh)}")
    if not ordered:
        lrows, rrows = sorted(lrows, key=sort_key), sorted(rrows, key=sort_key)
    if len(lrows) != len(rrows):
        diffs.append(f"row count: {len(lrows)} != {len(rrows)}")
    # Walk both sorted sides together, so one missing row shows as that row, not as every row
    # after it; in file order (--ordered) the rows pair by position.
    i = j = 0
    while i < len(lrows) or j < len(rrows):
        if i < len(lrows) and j < len(rrows):
            a, b = lrows[i], rrows[j]
            if len(a) == len(b) and all(cells_equal(x, y) for x, y in zip(a, b)):
                i, j = i + 1, j + 1
                continue
            if ordered or len(a) != len(b):
                diffs.append(f"row {i + 1}: {show(a)} != {show(b)}")
                i, j = i + 1, j + 1
                continue
            if sort_key(a) < sort_key(b):
                diffs.append(f"only left: {show(a)}")
                i += 1
            else:
                diffs.append(f"only right: {show(b)}")
                j += 1
        elif i < len(lrows):
            diffs.append(f"only left: {show(lrows[i])}")
            i += 1
        else:
            diffs.append(f"only right: {show(rrows[j])}")
            j += 1
    return diffs, len(lrows)


def main(argv):
    p = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    p.add_argument("--ordered", action="store_true", help="the query has an ORDER BY")
    p.add_argument("left")
    p.add_argument("right")
    try:
        args = p.parse_args(argv)
    except SystemExit as e:
        return 2 if e.code else 0
    try:
        left, right = read(args.left), read(args.right)
    except (OSError, ValueError, csv.Error) as e:
        print(f"compare-results: {e}", file=sys.stderr)
        return 2
    diffs, rows = compare(left, right, args.ordered)
    if not diffs:
        print(f"equal: {rows} rows ({args.left} = {args.right})")
        return 0
    print(f"different: {args.left} != {args.right}")
    for d in diffs[:SHOWN]:
        print(f"  {d}")
    if len(diffs) > SHOWN:
        print(f"  ... {len(diffs) - SHOWN} more")
    return 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
