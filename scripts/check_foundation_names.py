#!/usr/bin/env python3
"""check_foundation_names.py: two rules of `scripts/check-disallowed.sh` over Rust sources
(Phase 29c, ADR 0041 decisions 7 and 8; review of items 4-5, findings 1, 3 and 5).

Usage:
    scripts/check_foundation_names.py hidden FILE...
    scripts/check_foundation_names.py reexports FILE...

Both read code only: comments (line, block, nested), string, byte-string, raw-string and char
literals are blanked first, line numbers kept, so a statement or path may span lines.

- `hidden`: reports every line of FILE... (the code of `rizzdb-query` and `rizzdb-bench`) that
  names a foundation type `rizzdb-txn` re-exports with `#[doc(hidden)]` methods
  (`Subscription`, `Published`, `LockStats`, `WaitHistogram`, `Timed`) or
  `subscribe_at_current`, the one engine function that hands out a subscription, as an
  identifier (raw identifiers included), or a distinctive hidden method after `.` or `::` on
  any receiver (among them `BitmapScan::as_request`, the one hidden method of an index type
  `rizzdb-txn` re-exports; review of Phase 29c item 7, F1). A generic method name (`push`, `read`, `lock`) needs a value of such a type,
  which code that never names the types or that function cannot obtain from the engine's
  API.
- `reexports`: reports every `pub use` of `rizzdb_base::locks` (directly or inside a brace
  group) in FILE... (the code of `rizzdb-txn`) other than the two allowed ones, and fails if
  `locks.rs` lacks its one: `rizzdb_txn::locks` re-exports exactly six items (ADR 0041
  decision 8). Limit: a re-export through another path (`pub use rizzdb_base as b;` then
  `b::locks::...`) is not followed.

Exit status: 0 nothing reported, 1 something reported, 2 a usage error.
"""

import re
import sys

# Names the crates above the engine never write: the re-exported foundation types whose
# methods are `#[doc(hidden)]`, and the one engine function that hands out a subscription.
NAMES = {
    "Subscription",
    "Published",
    "LockStats",
    "WaitHistogram",
    "Timed",
    "subscribe_at_current",
}
# Hidden methods with distinctive names, flagged after `.` or `::` on any receiver.
METHODS = {
    "cancel",
    "with_locks",
    "without_patches",
    "queued_mutations",
    "lock_ranked",
    "lock_std",
    "record_wait",
    "as_request",
}


def code_of(src):
    """`src` with comments, string, byte-string, raw-string and char literals blanked
    (newlines kept, so line numbers hold)."""
    out, i, n = [], 0, len(src)

    def blank(a, b):
        out.append("".join(c if c == "\n" else " " for c in src[a:b]))

    while i < n:
        c = src[i]
        if src.startswith("//", i):
            j = src.find("\n", i)
            j = n if j < 0 else j
            blank(i, j)
            i = j
        elif src.startswith("/*", i):
            depth, j = 1, i + 2
            while j < n and depth:
                if src.startswith("/*", j):
                    depth, j = depth + 1, j + 2
                elif src.startswith("*/", j):
                    depth, j = depth - 1, j + 2
                else:
                    j += 1
            blank(i, j)
            i = j
        elif (m := re.compile(r'(?:b|c)?r(#*)"').match(src, i)) and (
            i == 0 or not (src[i - 1].isalnum() or src[i - 1] == "_")
        ):
            close = '"' + m.group(1)
            j = src.find(close, m.end())
            j = n if j < 0 else j + len(close)
            blank(i, j)
            i = j
        elif c == '"' or (
            src.startswith(('b"', 'c"'), i)
            and (i == 0 or not (src[i - 1].isalnum() or src[i - 1] == "_"))
        ):
            j = i + (1 if c == '"' else 2)
            while j < n and src[j] != '"':
                j += 2 if src[j] == "\\" else 1
            blank(i, j + 1)
            i = j + 1
        elif c == "'" or (c == "b" and src.startswith("b'", i)):
            k = i + (1 if c == "'" else 2)
            m = re.compile(
                r"\\(?:x[0-9a-fA-F]{2}|u\{[0-9a-fA-F]*\}|.)'|[^\\\n]'"
            ).match(src, k)
            if m:  # a char literal; otherwise a lifetime or label
                blank(i, m.end())
                i = m.end()
            else:
                out.append(c)
                i += 1
        else:
            out.append(c)
            i += 1
    return "".join(out)


TOKEN = re.compile(r"(?:r#)?[A-Za-z_][A-Za-z0-9_]*|::|\.|\S")

ALLOWED = {
    "locks.rs": "pub use rizzdb_base::locks::{BUCKETS, LockClass, LockStats, LockStatsSnapshot, "
    "WORK_BOUND, rank};",
    "lib.rs": "pub use rizzdb_base::locks::WaitHistogram;",
}
REEXPORT = re.compile(
    r"\bpub\s+use\s+(?:::\s*)?rizzdb_base\s*::\s*(?:locks\b|\{[^;]*\blocks\b)[^;]*;"
)


def hidden(paths):
    found = False
    for path in paths:
        with open(path, encoding="utf-8") as f:
            src = f.read()
        code, lines = code_of(src), src.split("\n")
        flagged, prev = set(), None
        for m in TOKEN.finditer(code):
            tok = m.group(0)
            name = tok.removeprefix("r#")
            if name in NAMES or (name in METHODS and prev in (".", "::")):
                flagged.add(code.count("\n", 0, m.start()) + 1)
            prev = tok
        for line in sorted(flagged):
            print(f"{path}:{line}: {lines[line - 1]}")
            found = True
    return found


def reexports(paths):
    found, seen = False, set()
    for path in paths:
        with open(path, encoding="utf-8") as f:
            code = code_of(f.read())
        base = path.rsplit("/", 1)[-1]
        for m in REEXPORT.finditer(code):
            stmt = " ".join(m.group(0).split())
            line = code.count("\n", 0, m.start()) + 1
            if path.endswith("/src/" + base) and ALLOWED.get(base) == stmt:
                seen.add(base)
                continue
            print(f"{path}:{line}: {stmt}")
            found = True
    if "locks.rs" not in seen:
        print("rizzdb-txn/src/locks.rs: the re-export of the six lock items is missing")
        found = True
    return found


if __name__ == "__main__":
    if len(sys.argv) < 3 or sys.argv[1] not in ("hidden", "reexports"):
        print(__doc__, file=sys.stderr)
        sys.exit(2)
    rule = hidden if sys.argv[1] == "hidden" else reexports
    sys.exit(1 if rule(sys.argv[2:]) else 0)
