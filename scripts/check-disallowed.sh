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
