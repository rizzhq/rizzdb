#!/usr/bin/env python3
"""check_index_gates.py: a rule of `scripts/check-disallowed.sh` over `crates/rizzdb-index/src`
(Phase 29c, review of item 7, F3).

Usage:
    scripts/check_index_gates.py FILE...

The index crate's test hooks are `pub` items of a library, so an ungated one is no longer
caught by `dead_code` (as it was while they were `pub(crate)` in `rizzdb-txn`). Every item
whose doc comment starts with `**Test support**` or `**Test only**` (the bold may hold a
trailing colon) must be compiled only with the `testing` feature: a `#[cfg(...)]` naming
`feature = "testing"` (not under `not(...)`) on the item itself, or on an enclosing block
(`impl`, inline `mod`, `trait`) whose header is in the same file. A file that is a module gated
in its parent (`src/testing.rs` and the files below `src/testing/`) is skipped. Reports
`FILE:LINE: <the item's line>` for every item that is not gated.

Exit status: 0 nothing reported, 1 something reported, 2 a usage error.
"""

import importlib.util
import os
import re
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
_spec = importlib.util.spec_from_file_location(
    "check_foundation_names", os.path.join(HERE, "check_foundation_names.py"))
_names = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(_names)

MARKER = re.compile(r"^\s*///\s*\*\*Test (support|only):?\*\*")
ATTR = re.compile(r"^\s*#\[")


def gated(attr_lines):
    """Whether one of `attr_lines` is a `cfg` that requires the `testing` feature."""
    for a in attr_lines:
        flat = re.sub(r"\s+", "", a)
        if not flat.startswith("#[cfg("):
            continue
        if 'feature="testing"' in flat and 'not(feature="testing")' not in flat:
            return True
    return False


def attrs_above(lines, i):
    """The attribute lines directly above line `i` (0-based), doc comments skipped."""
    out, k = [], i - 1
    while k >= 0 and (ATTR.match(lines[k]) or lines[k].strip().startswith("///")):
        if ATTR.match(lines[k]):
            out.append(lines[k])
        k -= 1
    return out


def enclosing_headers(code, line_starts, pos):
    """For each block open at offset `pos` of `code`: the 0-based lines from its header's start
    (after the previous `;`, `{` or `}`, so its attributes included) to its `{`."""
    stack = []
    for idx in range(pos):
        c = code[idx]
        if c == "{":
            start = max(code.rfind(";", 0, idx), code.rfind("{", 0, idx), code.rfind("}", 0, idx))
            start += 1
            while start < idx and code[start].isspace():
                start += 1
            stack.append((line_of(line_starts, start), line_of(line_starts, idx)))
        elif c == "}" and stack:
            stack.pop()
    return stack


def line_of(line_starts, pos):
    lo, hi = 0, len(line_starts) - 1
    while lo < hi:
        mid = (lo + hi + 1) // 2
        if line_starts[mid] <= pos:
            lo = mid
        else:
            hi = mid - 1
    return lo


def check(path):
    base = path.replace(os.sep, "/")
    if base.endswith("/src/testing.rs") or "/src/testing/" in base:
        return []
    with open(path, encoding="utf-8") as f:
        src = f.read()
    lines = src.split("\n")
    code = _names.code_of(src)
    line_starts = [0]
    for m in re.finditer("\n", src):
        line_starts.append(m.end())
    out = []
    for i, line in enumerate(lines):
        if not MARKER.match(line) or (i > 0 and lines[i - 1].strip().startswith("///")):
            continue
        j = i
        while j < len(lines) and (lines[j].strip().startswith("///") or ATTR.match(lines[j])):
            j += 1
        if j >= len(lines):
            continue
        if gated(attrs_above(lines, j)):
            continue
        heads = enclosing_headers(code, line_starts, line_starts[j])
        if any(gated(attrs_above(lines, s) + lines[s:e + 1]) for s, e in heads):
            continue
        out.append(f"{path}:{j + 1}: {lines[j]}")
    return out


def main(argv):
    if not argv:
        print(__doc__.strip().split("\n\n")[1], file=sys.stderr)
        return 2
    report = []
    for f in argv:
        report += check(f)
    for r in report:
        print(r)
    return 1 if report else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
