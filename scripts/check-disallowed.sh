#!/usr/bin/env bash
# Succeeds only if clippy flags every disallowed method and type in clippy.toml on the fixture,
# proving that the ADR 0011 lint configuration is active and has no unresolvable paths. The
# fixture uses each disallowed path exactly once.
set -uo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
expected=$(grep -c 'path = ' "$root/clippy.toml")
cd "$root/tests/fixtures/disallowed"
output=$(cargo clippy --quiet -- -D warnings 2>&1)
status=$?

if grep -Eq "does not refer to (a reachable|an existing)" <<<"$output"; then
  echo "check-disallowed: clippy.toml lists a path that does not exist:" >&2
  grep -E "does not refer to (a reachable|an existing)" <<<"$output" >&2
  exit 1
fi
flagged=$(grep -Ec "use of a disallowed (method|type)" <<<"$output")
if [ "$status" -eq 0 ] || [ "$flagged" -ne "$expected" ]; then
  echo "check-disallowed: expected $expected disallowed-method/type errors, got $flagged (clippy exit $status)" >&2
  echo "$output" >&2
  exit 1
fi
echo "check-disallowed: ok ($flagged/$expected methods and types flagged)"

# Phase 16 (spec, "Reading paths"): positional slot reads of rows in nexdb-txn and nexdb-query
# go through `Row::slot` / `Row::get_or`, which read rows stored under older definitions;
# `.values()[` is allowed only on a line marked `// slot: <why the row has the slot>` (or the
# line after such a marker). Test code (test files and an inline `#[cfg(test)]` /
# `#[cfg(all(test, …))]` module, to the end of the file) is exempt.
slot_violations=$(
  find "$root/crates/nexdb-txn/src" "$root/crates/nexdb-query/src" -name '*.rs' \
    ! -name '*tests.rs' ! -name '*_loom.rs' -print0 |
    xargs -0 awk '
      FNR == 1 { done = 0; marked = 0; cfg = 0 }
      done { next }
      cfg && /^#\[/ { next }
      cfg && /^(pub(\(crate\))? )?mod [a-z_0-9]+ \{/ { done = 1; next }
      { cfg = 0 }
      /^#\[cfg\((all\()?test/ { cfg = 1; next }
      /\/\/ slot:/ { if ($0 ~ /\.values\(\)\[/) { marked = 0; next } marked = 1; next }
      /\.values\(\)\[/ { if (!marked) print FILENAME ":" FNR ": " $0 }
      { marked = 0 }
    '
)
if [ -n "$slot_violations" ]; then
  echo "check-disallowed: positional slot reads without Row::slot or a '// slot:' marker:" >&2
  echo "$slot_violations" >&2
  exit 1
fi
echo "check-disallowed: slot reads ok"
