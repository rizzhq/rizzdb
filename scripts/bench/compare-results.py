#!/usr/bin/env python3
"""Compares two query results written as CSV, row by row (Phase 30b item 9, spec "Harness and
protocol", "Cross-check"; review of items 9-12, rows 6 and 7).

    compare-results.py [--ordered] [--min-rows N] [--float-columns A,B] LEFT.csv RIGHT.csv

Both files start with a header line; the headers must be equal. Each cell is one of three
kinds, by its text:

- a plain literal: an integer or decimal without an exponent (`-12`, `0.50`, `.5`);
- a float form: a number with an exponent (`1e-3`, `2.5E+6`), `inf`, `infinity` or `nan`;
- a string: anything else (the empty cell included).

The rule: two plain literals are equal only when their texts are equal. So long decimals
compare exactly (`12345678901234567.89` != `...88`), and numbers written differently are
different (`1.0` != `1.00`, `3` != `3.0`, `007` != `7`): both engines write integers in
canonical form, so for integers text equality is numeric equality, and anything else fails
closed. Two numbers of which at least one is in float form, and two numbers in a column named
by `--float-columns`, compare with a relative tolerance of 1e-9 (|a - b| <= 1e-9 * max(|a|,
|b|); nan equals nan; an infinity equals only itself), in exact decimal arithmetic, so huge
values do not overflow (a difference beyond the decimal range is reported as "cannot
compare"). A string equals only the same string. Q1-Q3 of the analytics comparison hold
integers only: they compare exactly.

Rows compare in file order with `--ordered` (a query with an ORDER BY), else both sides are
sorted first (numbers by value, nan last, then strings) and walked together, so a missing
row shows as that row. Under the tolerance, values that are equal but sort in a different
order on the two sides can pair wrongly: that is reported as a difference (fails closed),
never as equal. `--min-rows N` fails the comparison when either side has fewer than N rows
(two empty results are otherwise equal).

Prints `equal: N rows` and exits 0, or prints each difference (at most 20, then their count)
and exits 1. Exits 2 on a usage or file error. The self-test is
`scripts/tests/compare_results_test.py`.
"""

import argparse
import csv
import decimal
import re
import sys

REL_TOL = decimal.Decimal("1e-9")
SHOWN = 20
PLAIN_RE = re.compile(r"^[+-]?([0-9]+(\.[0-9]*)?|\.[0-9]+)$")
FLOAT_RE = re.compile(
    r"^[+-]?(([0-9]+(\.[0-9]*)?|\.[0-9]+)[eE][+-]?[0-9]+|inf|infinity|nan)$",
    re.IGNORECASE,
)
PLAIN, FLOAT, STRING = 0, 1, 2
# Enough digits for the tolerance test on any two literals of up to 60 significant digits.
CONTEXT = decimal.Context(prec=80, traps=[decimal.Overflow, decimal.InvalidOperation])


class CannotCompare(Exception):
    pass


def cell(text):
    """A cell as (kind, text, value): the value is a Decimal for numbers, else None."""
    if PLAIN_RE.match(text):
        return (PLAIN, text, decimal.Decimal(text))
    if FLOAT_RE.match(text):
        return (FLOAT, text, decimal.Decimal(text))
    return (STRING, text, None)


def sort_key(row):
    # Numbers sort together by value (nan last, ties by text); strings after numbers.
    key = []
    for kind, text, value in row:
        if kind == STRING:
            key.append((1, False, decimal.Decimal(0), text))
        elif value.is_nan():
            key.append((0, True, decimal.Decimal(0), text))
        else:
            key.append((0, False, value, text))
    return key


def cells_equal(a, b, tolerant):
    """Whether cells a and b are equal; `tolerant`: the column is in --float-columns."""
    (ka, ta, va), (kb, tb, vb) = a, b
    if ka == STRING or kb == STRING:
        return ta == tb  # equal texts are of one kind
    if ka == PLAIN and kb == PLAIN and not tolerant:
        return ta == tb
    if va.is_nan() or vb.is_nan():
        return va.is_nan() and vb.is_nan()
    if va.is_infinite() or vb.is_infinite():
        return va == vb
    try:
        diff = CONTEXT.abs(CONTEXT.subtract(va, vb))
        bound = CONTEXT.multiply(REL_TOL, CONTEXT.max_mag(va, vb).copy_abs())
    except decimal.DecimalException as e:
        raise CannotCompare(f"cannot compare {ta} with {tb}: {type(e).__name__}") from e
    return diff <= bound


def read(path):
    with open(path, newline="", encoding="utf-8") as f:
        rows = list(csv.reader(f))
    if not rows:
        raise ValueError(f"{path}: no header line")
    return rows[0], [[cell(c) for c in r] for r in rows[1:]]


def show(row):
    return ",".join(text for _, text, _ in row)


def compare(left, right, ordered, float_columns=frozenset()):
    """The differences between two (header, rows) results, as text lines, and the left
    side's row count."""
    (lh, lrows), (rh, rrows) = left, right
    diffs = []
    if lh != rh:
        diffs.append(f"header: {','.join(lh)} != {','.join(rh)}")
    tolerant = [name in float_columns for name in lh]
    if not ordered:
        lrows, rrows = sorted(lrows, key=sort_key), sorted(rrows, key=sort_key)
    if len(lrows) != len(rrows):
        diffs.append(f"row count: {len(lrows)} != {len(rrows)}")

    def rows_equal(a, b):
        if len(a) != len(b):
            return False
        for k, (x, y) in enumerate(zip(a, b)):
            try:
                if not cells_equal(x, y, k < len(tolerant) and tolerant[k]):
                    return False
            except CannotCompare as e:
                diffs.append(str(e))
                return False
        return True

    # Walk both sorted sides together, so one missing row shows as that row, not as every row
    # after it; in file order (--ordered) the rows pair by position.
    i = j = 0
    while i < len(lrows) or j < len(rrows):
        if i < len(lrows) and j < len(rrows):
            a, b = lrows[i], rrows[j]
            if rows_equal(a, b):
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


def non_negative(text):
    n = int(text)
    if n < 0:
        raise argparse.ArgumentTypeError(f"not a row count: {text}")
    return n


def main(argv):
    p = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    p.add_argument("--ordered", action="store_true", help="the query has an ORDER BY")
    p.add_argument(
        "--min-rows",
        type=non_negative,
        default=0,
        metavar="N",
        help="fail when either side has fewer than N rows (default 0)",
    )
    p.add_argument(
        "--float-columns",
        default="",
        metavar="A,B",
        help="columns whose numbers compare with the float tolerance",
    )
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
    float_columns = frozenset(c for c in args.float_columns.split(",") if c)
    unknown = sorted(float_columns - set(left[0]))
    if unknown:
        print(
            f"compare-results: --float-columns: no column {', '.join(unknown)} in {args.left}",
            file=sys.stderr,
        )
        return 2
    diffs, rows = compare(left, right, args.ordered, float_columns)
    if min(len(left[1]), len(right[1])) < args.min_rows:
        diffs.insert(
            0, f"too few rows: {len(left[1])} and {len(right[1])} (at least {args.min_rows})"
        )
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
