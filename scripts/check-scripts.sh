#!/usr/bin/env bash
# Phase 28 (spec, "Lints"): lints the repository's scripts. `bash -n` and `shellcheck` on every
# `scripts/**/*.sh`; `ruff check` and `python3 -m py_compile` (compiled into a temporary
# directory, nothing written beside the sources) on the bench gateway, `scripts/*.py`,
# `scripts/bench/*.py` and `scripts/tests/*.py`; then the self-tests of
# `bench/compare-results.py` (Phase 30b item 9), of the bench gateway's outbound side (item
# 11, `flask` and `google-auth` faked) and of `bench/gce-startup.sh`'s failure paths with
# stubbed tools (item 12), the fixture self-tests of `check-move.py`
# (Phase 29b spec, "Move discipline": scratch git repositories, the pinned `rustfmt`), of
# `check-mir.sh` (scratch cargo crates built on the pinned toolchain, about 20 s) and of
# `count-lines.sh`. A
# missing tool is an error, never a silent skip. Run it when `scripts/` changes (CI:
# `.github/workflows/scripts.yml`).
#
# CHECK_SCRIPTS_SKIP_SHELLCHECK=1 runs everything but `shellcheck` and ends with the line
# `shellcheck: SKIPPED`; it is the only way to pass without the tool, and a claim resting on
# such a run says "shellcheck not run".
set -uo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
install="pip install ruff shellcheck-py"
skip_shellcheck="${CHECK_SCRIPTS_SKIP_SHELLCHECK:-0}"
failed=0

need() {
  if ! command -v "$1" >/dev/null 2>&1; then
    echo "check-scripts: '$1' is not installed (install: ${2:-$install})" >&2
    exit 1
  fi
}
need bash
need python3
need ruff
if [ "$skip_shellcheck" != 1 ]; then
  need shellcheck
fi

mapfile -d '' shell_files < <(find "$root/scripts" -name '*.sh' -type f -print0 | sort -z)
if [ "${#shell_files[@]}" -eq 0 ]; then
  echo "check-scripts: no shell scripts found under scripts/" >&2
  exit 1
fi
for f in "${shell_files[@]}"; do
  if ! bash -n "$f"; then
    echo "check-scripts: bash -n failed: ${f#"$root"/}" >&2
    failed=1
  fi
done
echo "check-scripts: bash -n on ${#shell_files[@]} scripts"

gateway="$root/scripts/bench/gateway"
mapfile -d '' python_files < <(find "$gateway" -name '*.py' -type f -print0 | sort -z)
if [ "${#python_files[@]}" -eq 0 ]; then
  echo "check-scripts: no Python files found under ${gateway#"$root"/}" >&2
  exit 1
fi
mapfile -d '' own_python < <(find "$root/scripts" "$root/scripts/bench" "$root/scripts/tests" -maxdepth 1 \
  -name '*.py' -type f -print0 | sort -zu)
if [ "${#own_python[@]}" -eq 0 ]; then
  echo "check-scripts: no Python files found under scripts/" >&2
  exit 1
fi
python_files+=("${own_python[@]}")
if ! ruff check --no-cache "$gateway" "${own_python[@]}"; then
  echo "check-scripts: ruff check failed" >&2
  failed=1
fi
cache="$(mktemp -d)"
trap 'rm -rf "$cache"' EXIT
for f in "${python_files[@]}"; do
  if ! PYTHONPYCACHEPREFIX="$cache" python3 -m py_compile "$f"; then
    echo "check-scripts: py_compile failed: ${f#"$root"/}" >&2
    failed=1
  fi
done
echo "check-scripts: ruff and py_compile on ${#python_files[@]} Python files"

if ! PYTHONPYCACHEPREFIX="$cache" python3 "$root/scripts/tests/compare_results_test.py"; then
  echo "check-scripts: compare-results.py self-test failed" >&2
  failed=1
fi
echo "check-scripts: compare-results.py self-test run"
if ! PYTHONPYCACHEPREFIX="$cache" python3 "$root/scripts/tests/gateway_test.py"; then
  echo "check-scripts: gateway self-test failed" >&2
  failed=1
fi
if ! "$root/scripts/tests/gce_startup_test.sh"; then
  echo "check-scripts: gce-startup.sh self-test failed" >&2
  failed=1
fi

need git "the system package manager"
need rustfmt "rustup component add rustfmt"
if ! PYTHONPYCACHEPREFIX="$cache" python3 "$root/scripts/tests/check_move_test.py"; then
  echo "check-scripts: check-move.py self-test failed" >&2
  failed=1
fi
echo "check-scripts: check-move.py self-test run"
need cargo "rustup (the toolchain pinned in rust-toolchain.toml)"
if ! "$root/scripts/check-mir.sh" --self-test; then
  echo "check-scripts: check-mir.sh self-test failed" >&2
  failed=1
fi
if ! "$root/scripts/count-lines.sh" --self-test; then
  echo "check-scripts: count-lines.sh self-test failed" >&2
  failed=1
fi

if [ "$skip_shellcheck" = 1 ]; then
  if [ "$failed" -ne 0 ]; then
    echo "check-scripts: failed" >&2
    echo "shellcheck: SKIPPED"
    exit 1
  fi
  echo "check-scripts: ok"
  echo "shellcheck: SKIPPED"
  exit 0
fi
if ! shellcheck "${shell_files[@]}"; then
  echo "check-scripts: shellcheck failed" >&2
  failed=1
fi
if [ "$failed" -ne 0 ]; then
  echo "check-scripts: failed" >&2
  exit 1
fi
echo "check-scripts: ok (shellcheck on ${#shell_files[@]} scripts)"
