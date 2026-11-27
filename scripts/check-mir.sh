#!/usr/bin/env bash
# Phase 29b (spec, "Move discipline", "MIR equality"): the compiler's half of the move check.
# Builds the crates a commit touches before and after it and compares the MIR rustc emits; the
# work is done by `scripts/check_mir.py`, whose header lists the method, the exact rustc flags,
# every normalisation and the limits.
#
# Usage: scripts/check-mir.sh REV [--configs dev,test,release,testing] [--crates a,b]
#                                 [--work DIR] [--keep] [--no-mir-inline [--inlined-release-report]]
#                                 [--self-test]
# Exit status: 0 EQUAL, 1 a difference (or a side that does not build), 2 a usage or tool error.
set -euo pipefail
exec python3 "$(cd "$(dirname "$0")" && pwd)/check_mir.py" "$@"
