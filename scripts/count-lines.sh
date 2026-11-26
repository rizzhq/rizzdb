#!/usr/bin/env bash
# Phase 29a (spec, "Line count", criterion 7): counts the Rust lines under `crates/` that are
# neither blank nor comment-only (a line whose first non-blank characters are `//`), per crate
# and in total, in three classes. The classification is fixed at the phase's first commit:
#
# - test: every file under a crate's `tests/` directory; the files below in `test_files`, which
#   are reachable only through a `mod` under `cfg(test)` or `cfg(loom)`; and inline test
#   modules, a column-0 `#[cfg(...test...)]` attribute (further column-0 attributes may follow)
#   then a column-0 `mod name {`, through the next column-0 `}`.
# - support: the files in `support_files`, which Phase 29a gates behind the `testing` feature.
#   They are listed from the start, so gating them moves nothing between classes.
# - production: everything else.
#
# A listed file that no longer exists counts zero. Usage: scripts/count-lines.sh
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root"

test_files=(
  crates/nexdb-log/src/checkpoint/edit_log_tests.rs
  crates/nexdb-log/src/checkpoint/edit_log_tests/crash_points.rs
  crates/nexdb-log/src/checkpoint/v2_tests.rs
  crates/nexdb-log/src/manifest/edit_tests.rs
  crates/nexdb-log/src/manifest/tests.rs
  crates/nexdb-lsm/src/colblock/tests.rs
  crates/nexdb-lsm/src/encoding/tests.rs
  crates/nexdb-query/src/exec_kernel_tests.rs
  crates/nexdb-txn/src/checkpoint_capture_tests.rs
  crates/nexdb-txn/src/close_loom.rs
  crates/nexdb-txn/src/close_tests.rs
  crates/nexdb-txn/src/index_file_tests.rs
  crates/nexdb-txn/src/lib_tests.rs
  crates/nexdb-txn/src/loom_read_guard/index.rs
  crates/nexdb-txn/src/loom_read_guard/mod.rs
  crates/nexdb-txn/src/lsm/colscan_tests.rs
  crates/nexdb-txn/src/lsm/publish/loom_tests.rs
  crates/nexdb-txn/src/lsm/tests.rs
  crates/nexdb-txn/src/pipeline_loom.rs
)

support_files=(
  crates/nexdb-log/src/state.rs
  crates/nexdb-log/src/testing.rs
  crates/nexdb-log/src/testing/full_state.rs
  crates/nexdb-txn/src/columnar.rs
  crates/nexdb-txn/src/testing.rs
  crates/nexdb-txn/src/lsm/colscan/merge_all.rs
)

in_list() {
  local needle="$1"
  shift
  local item
  for item in "$@"; do
    [ "$item" = "$needle" ] && return 0
  done
  return 1
}

# Prints "<code lines outside inline test modules> <code lines inside them>" for one file.
count_file() {
  awk '
    function code(line) { return line !~ /^[ \t]*$/ && line !~ /^[ \t]*\/\// }
    {
      if (in_mod) {
        if (code($0)) inner++
        if ($0 ~ /^\}/) in_mod = 0
        next
      }
      if (pending) {
        if ($0 ~ /^#\[/) { held++; next }
        if ($0 ~ /^(pub(\([a-z]+\))? )?mod [A-Za-z_][A-Za-z0-9_]* *\{/) {
          inner += held + 1
          in_mod = ($0 !~ /\}[ \t]*$/)
          pending = 0
          next
        }
        outer += held
        pending = 0
      }
      if ($0 ~ /^#\[cfg\(.*test.*\)\]/) { pending = 1; held = 1; next }
      if (code($0)) outer++
    }
    END {
      if (pending) outer += held
      print outer + 0, inner + 0
    }
  ' "$1"
}

declare -A prod support tests
crates=()
while IFS= read -r -d '' file; do
  file="${file#./}"
  crate="${file#crates/}"
  crate="${crate%%/*}"
  if [ -z "${prod[$crate]+x}" ]; then
    crates+=("$crate")
    prod[$crate]=0
    support[$crate]=0
    tests[$crate]=0
  fi
  read -r outer inner < <(count_file "$file")
  if [[ "$file" == crates/"$crate"/tests/* ]] || in_list "$file" "${test_files[@]}"; then
    tests[$crate]=$((tests[$crate] + outer + inner))
  elif in_list "$file" "${support_files[@]}"; then
    support[$crate]=$((support[$crate] + outer))
    tests[$crate]=$((tests[$crate] + inner))
  else
    prod[$crate]=$((prod[$crate] + outer))
    tests[$crate]=$((tests[$crate] + inner))
  fi
done < <(find crates -name '*.rs' -type f -not -path '*/target/*' -print0 | sort -z)

total_prod=0
total_support=0
total_tests=0
printf '%-14s %10s %10s %10s\n' crate production support test
for crate in "${crates[@]}"; do
  printf '%-14s %10d %10d %10d\n' "$crate" "${prod[$crate]}" "${support[$crate]}" "${tests[$crate]}"
  total_prod=$((total_prod + prod[$crate]))
  total_support=$((total_support + support[$crate]))
  total_tests=$((total_tests + tests[$crate]))
done
printf '%-14s %10d %10d %10d\n' total "$total_prod" "$total_support" "$total_tests"
