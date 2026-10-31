#!/usr/bin/env bash
# Succeeds only if clippy rejects the fixture with `disallowed_methods`, proving that the
# ADR 0011 lint configuration in clippy.toml is active.
set -uo pipefail

cd "$(dirname "$0")/../tests/fixtures/disallowed"
if output=$(cargo clippy --quiet -- -D warnings 2>&1); then
  echo "check-disallowed: clippy accepted the fixture; clippy.toml is not applied" >&2
  exit 1
fi
if ! grep -q "disallowed_methods" <<<"$output"; then
  echo "check-disallowed: clippy failed for another reason:" >&2
  echo "$output" >&2
  exit 1
fi
echo "check-disallowed: ok"
