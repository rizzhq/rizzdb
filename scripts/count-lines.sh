#!/usr/bin/env bash
# Phase 29a (spec, "Line count", criterion 7): counts the Rust lines under `crates/` that are
# neither blank nor comment-only (a line whose first non-blank characters are `//`), per crate
# and in total, in three classes. The classification is fixed at the phase's first commit:
#
# - test: every file under a crate's `tests/` directory; the files below in `test_files`, which
#   are reachable only through a `mod` under `cfg(test)` or `cfg(loom)`; and inline test
#   modules, a column-0 `#[cfg(...)]` attribute that names `test` or `loom` as a word outside
#   `not(...)` and outside string literals (so not `feature = "testing"`, not `not(test)`;
#   further column-0 attributes may follow) then a column-0 `mod name {`, through the next
#   column-0 `}`. Any attribute, the `cfg` included, may span several lines: its lines are
#   joined until its `[` and `]` balance, counted with string literals and `//` comments
#   stripped (so a bracket inside a string is not counted).
# - support: the files in `support_files`, which Phase 29a gates behind the `testing` feature.
#   They are listed from the start, so gating them moves nothing between classes; a file split
#   out later from a counted file, holding only `testing`-gated code, is listed in its commit
#   (Phase 29c, review of item 7, F4: `ordered/probe.rs`).
# - production: everything else.
#
# Only files tracked by git (`git ls-files`) are counted, from the working tree; untracked files
# are not. Errors (exit 1, nothing printed on stdout; Phase 29b, the review of this script at the
# Phase 29a close):
#
# - a listed test or support file that git does not track, or a tracked file missing from the
#   working tree;
# - a file under `crates/*/src` that looks like a test file (named `*tests.rs` or `*_loom.rs`,
#   under a `loom_*/` or a `tests/` directory, or under the module directory of a file in
#   `test_files`, such as `x_tests/y.rs` for `x_tests.rs`: a child module of a test module)
#   and is not in `test_files`;
# - a file where the number of test-gated inline modules (a `#[cfg(...)]` attribute as above at
#   any indentation, then only attributes, comments or blank lines, then `mod name {`, outside a
#   counted test module) differs from the number counted as test (an indented or
#   comment-separated test module would otherwise count as production);
# - a failure of `awk` or `git` (the message names the step and, for `awk`, the file).
#
# Usage: scripts/count-lines.sh [--self-test]
#   --self-test  runs the fixtures (a scratch git repository) and prints `count-lines: self-test ok`.
set -euo pipefail
export LC_ALL=C

root="$(cd "$(dirname "$0")/.." && pwd)"
script="$root/scripts/count-lines.sh"

test_files=(
  crates/rizzdb-log/src/checkpoint/edit_log_tests.rs
  crates/rizzdb-log/src/checkpoint/edit_log_tests/crash_points.rs
  crates/rizzdb-log/src/checkpoint/v2_tests.rs
  crates/rizzdb-log/src/manifest/edit_tests.rs
  crates/rizzdb-log/src/manifest/tests.rs
  crates/rizzdb-lsm/src/colblock/tests.rs
  crates/rizzdb-lsm/src/encoding/tests.rs
  crates/rizzdb-query/src/exec_kernel_tests.rs
  crates/rizzdb-index/src/file_tests.rs
  crates/rizzdb-txn/src/checkpoint_capture_tests.rs
  crates/rizzdb-txn/src/close_loom.rs
  crates/rizzdb-txn/src/close_tests.rs
  crates/rizzdb-txn/src/executor/pool_loom.rs
  crates/rizzdb-txn/src/executor/pool_tests.rs
  crates/rizzdb-txn/src/index/loom_tests.rs
  crates/rizzdb-txn/src/index/tests.rs
  crates/rizzdb-txn/src/index_file_engine_tests.rs
  crates/rizzdb-txn/src/lib_tests.rs
  crates/rizzdb-txn/src/loom_read_guard/index.rs
  crates/rizzdb-txn/src/loom_read_guard/mod.rs
  crates/rizzdb-txn/src/lsm/colscan_tests.rs
  crates/rizzdb-txn/src/lsm/publish/loom_tests.rs
  crates/rizzdb-txn/src/lsm/tests.rs
  crates/rizzdb-txn/src/pipeline_loom.rs
  crates/rizzdb-txn/src/sync_tests.rs
)

support_files=(
  crates/rizzdb-index/src/testing.rs
  crates/rizzdb-index/src/testing/fixture.rs
  crates/rizzdb-log/src/state.rs
  crates/rizzdb-log/src/testing.rs
  crates/rizzdb-log/src/testing/full_state.rs
  crates/rizzdb-lsm/src/colscan/merge_all.rs
  crates/rizzdb-txn/src/columnar.rs
  crates/rizzdb-txn/src/ordered/probe.rs
  crates/rizzdb-txn/src/testing.rs
)

# Prints "<code lines outside inline test modules> <code lines inside them>" for one file, or
# exits 3 with a message on stderr when the self-check of the module count fails.
count_file() {
  awk '
    function code(line) { return line !~ /^[ \t]*$/ && line !~ /^[ \t]*\/\// }
    function skippable(line) { return line ~ /^[ \t]*$/ || line ~ /^[ \t]*\/\// || line ~ /^[ \t]*#\[/ }
    # The line with each string literal replaced by `""` (escapes inside it honoured), so a
    # bracket or a `//` inside a string is not seen.
    function strip(line) { gsub(/"([^"\\]|\\.)*"/, "\"\"", line); return line }
    # The `[` minus `]` of a line.
    function bdelta(line,   o, c) {
      o = gsub(/\[/, "[", line); c = gsub(/\]/, "]", line); return o - c
    }
    # 1 when the line is a `#[cfg(...)]` attribute (any indentation) whose predicate names
    # `test` or `loom` as a word outside `not(...)` and outside string literals.
    function test_cfg(line,   c, m, r) {
      if (line !~ /^[ \t]*#\[cfg\(.*\)\][ \t]*(\/\/.*)?$/) return 0
      c = line
      sub(/^[ \t]*#\[cfg\(/, "", c)
      sub(/\)\][ \t]*(\/\/.*)?$/, "", c)
      gsub(/"[^"]*"/, "\"\"", c)
      while (match(c, /[A-Za-z_]*\([^()]*\)/)) {
        m = substr(c, RSTART, RLENGTH)
        if (m ~ /^not\(/) r = " "
        else {
          r = m
          sub(/^[A-Za-z_]*\(/, " ", r)
          sub(/\)$/, " ", r)
        }
        c = substr(c, 1, RSTART - 1) r substr(c, RSTART + RLENGTH)
      }
      return (" " c " ") ~ /[^A-Za-z0-9_](test|loom)[^A-Za-z0-9_]/
    }
    {
      if (in_mod) {
        if (code($0)) inner++
        if ($0 ~ /^\}/) in_mod = 0
        next
      }
      # A logical line: an attribute whose brackets do not balance on its line is joined with
      # the lines that follow until they do (strings stripped first, then `//` comments;
      # blank and comment-only lines are left out). `w` is its number of code lines.
      line = $0
      w = code($0)
      if (line ~ /^[ \t]*#\[/) {
        line = strip(line)
        sub(/\/\/.*$/, "", line)
        d = bdelta(line)
        while (d > 0 && (getline nxt) > 0) {
          if (!code(nxt)) continue
          w++
          nxt = strip(nxt)
          sub(/\/\/.*$/, "", nxt)
          d += bdelta(nxt)
          line = line " " nxt
        }
      }
      # The self-check: every test-gated inline module outside a counted one.
      if (test_cfg(line)) cand = 1
      else if (cand && !skippable(line)) {
        if (line ~ /^[ \t]*(pub(\([^)]*\))? )?mod [A-Za-z_][A-Za-z0-9_]* *\{/) found++
        cand = 0
      }
      if (pending) {
        if (line ~ /^#\[/) { held += w; next }
        if (line ~ /^(pub(\([a-z]+\))? )?mod [A-Za-z_][A-Za-z0-9_]* *\{/) {
          inner += held + w
          in_mod = (line !~ /\}[ \t]*$/)
          pending = 0
          entered++
          next
        }
        outer += held
        pending = 0
      }
      if (line ~ /^#\[cfg\(/ && test_cfg(line)) { pending = 1; held = w; next }
      outer += w
    }
    END {
      if (pending) outer += held
      if (found + 0 != entered + 0) {
        printf "count-lines: %s: %d test-gated inline module(s), %d counted as test (an indented or comment-separated test module?)\n", FILENAME, found, entered > "/dev/stderr"
        exit 3
      }
      print outer + 0, inner + 0
    }
  ' "$1"
}

# Counts the tracked files of the repository in the current directory against `test_files`
# and `support_files`; prints the table, or the errors on stderr and returns 1.
count_tree() {
  local listing file crate counts outer inner base rel dir status
  local -a files errors=()
  local -A tracked=() listed_test=() listed_support=() prod=() support=() tests=()
  local -a crates=()

  listing="$(git -c core.quotePath=false ls-files -- 'crates/*.rs')" || {
    echo "count-lines: git ls-files failed" >&2
    return 1
  }
  files=()
  if [ -n "$listing" ]; then
    mapfile -t files <<<"$listing"
  fi
  for file in "${files[@]}"; do
    tracked[$file]=1
  done
  local -a test_dirs=()
  for file in "${test_files[@]}"; do
    listed_test[$file]=1
    [ -n "${tracked[$file]+x}" ] || errors+=("listed test file is not tracked by git: $file")
    if [[ "$file" == */mod.rs ]]; then
      test_dirs+=("${file%/mod.rs}/")
    else
      test_dirs+=("${file%.rs}/")
    fi
  done
  for file in "${support_files[@]}"; do
    listed_support[$file]=1
    [ -n "${tracked[$file]+x}" ] || errors+=("listed support file is not tracked by git: $file")
  done
  for file in "${files[@]}"; do
    [ -f "$file" ] || errors+=("tracked file missing from the working tree: $file")
    if [[ "$file" == crates/*/src/* ]]; then
      base="${file##*/}"
      rel="/${file#crates/*/src/}"
      if [[ "$base" == *tests.rs || "$base" == *_loom.rs || "$rel" == */loom_*/* ||
        "$rel" == */tests/* ]] &&
        [ -z "${listed_test[$file]+x}" ]; then
        errors+=("test file not in test_files: $file")
      elif [ -z "${listed_test[$file]+x}" ]; then
        for dir in "${test_dirs[@]}"; do
          if [[ "$file" == "$dir"* ]]; then
            errors+=("file under the module directory of a test file, not in test_files: $file")
            break
          fi
        done
      fi
    fi
  done
  if [ "${#errors[@]}" -gt 0 ]; then
    printf 'count-lines: %s\n' "${errors[@]}" >&2
    return 1
  fi

  for file in "${files[@]}"; do
    crate="${file#crates/}"
    crate="${crate%%/*}"
    if [ -z "${prod[$crate]+x}" ]; then
      crates+=("$crate")
      prod[$crate]=0
      support[$crate]=0
      tests[$crate]=0
    fi
    status=0
    counts="$(count_file "$file")" || status=$?
    if [ "$status" -ne 0 ]; then
      echo "count-lines: awk failed (status $status) counting $file" >&2
      return 1
    fi
    if ! [[ "$counts" =~ ^[0-9]+\ [0-9]+$ ]]; then
      echo "count-lines: unexpected awk output for $file: '$counts'" >&2
      return 1
    fi
    read -r outer inner <<<"$counts"
    if [[ "$file" == crates/"$crate"/tests/* ]] || [ -n "${listed_test[$file]+x}" ]; then
      tests[$crate]=$((tests[$crate] + outer + inner))
    elif [ -n "${listed_support[$file]+x}" ]; then
      support[$crate]=$((support[$crate] + outer))
      tests[$crate]=$((tests[$crate] + inner))
    else
      prod[$crate]=$((prod[$crate] + outer))
      tests[$crate]=$((tests[$crate] + inner))
    fi
  done

  local total_prod=0 total_support=0 total_tests=0
  printf '%-14s %10s %10s %10s\n' crate production support test
  for crate in "${crates[@]}"; do
    printf '%-14s %10d %10d %10d\n' "$crate" "${prod[$crate]}" "${support[$crate]}" "${tests[$crate]}"
    total_prod=$((total_prod + prod[$crate]))
    total_support=$((total_support + support[$crate]))
    total_tests=$((total_tests + tests[$crate]))
  done
  printf '%-14s %10d %10d %10d\n' total "$total_prod" "$total_support" "$total_tests"
}

# The fixtures. Each case runs `count_tree` in a scratch repository and checks its output.
self_test() {
  local tmp fails=0 out err
  tmp="$(mktemp -d)"
  # shellcheck disable=SC2064 # expand now: the path is fixed
  trap "rm -rf '$tmp'" EXIT
  git -C "$tmp" init -q
  mkdir -p "$tmp/crates/a/src" "$tmp/crates/a/tests"
  cat >"$tmp/crates/a/src/lib.rs" <<'EOF'
fn a() {}
#[cfg(test)]
mod tests {
    fn t() {}
}
#[cfg(feature = "testing")]
#[doc(hidden)]
pub mod oracle {
    fn o() {}
}
#[cfg(not(test))]
mod prod {
    fn p() {}
}
#[cfg(loom)]
mod model {
    fn l() {}
}
#[cfg(all(test, not(loom)))]
#[allow(dead_code)]
mod tests2 {
    fn t2() {}
}
#[cfg(any(feature = "test", not(all(test, loom))))]
mod other {}
#[cfg(test)]
fn helper() {}
EOF
  printf 'fn s() {}\n' >"$tmp/crates/a/src/support.rs"
  printf 'fn t() {}\n' >"$tmp/crates/a/src/listed_tests.rs"
  printf 'fn i() {}\n' >"$tmp/crates/a/tests/it.rs"
  git -C "$tmp" add crates
  # Expected: production 1 + 5 (oracle) + 4 (prod) + 2 (other) + 2 (helper) = 14; support 1;
  # test 4 (tests) + 4 (model) + 5 (tests2) + 1 + 1 = 15.
  check() { # name, expected status, expected stdout last line or stderr fragment
    local name="$1" want_status="$2" want="$3" status=0
    out="$(cd "$tmp" && count_tree 2>"$tmp/.err")" || status=$?
    err="$(cat "$tmp/.err")"
    if [ "$want_status" = 0 ]; then
      if [ "$status" -ne 0 ] || [ "$(tail -n 1 <<<"$out")" != "$want" ]; then
        echo "count-lines: self-test '$name' failed: status $status, got '$(tail -n 1 <<<"$out")' want '$want'; $err" >&2
        fails=1
      fi
    elif [ "$status" -eq 0 ] || [ -n "$out" ] || [[ "$err" != *"$want"* ]]; then
      echo "count-lines: self-test '$name' failed: status $status, stdout '$out', stderr '$err', want '$want'" >&2
      fails=1
    fi
  }
  local total
  total="$(printf '%-14s %10d %10d %10d' total 14 1 15)"
  test_files=(crates/a/src/listed_tests.rs)
  support_files=(crates/a/src/support.rs)
  check "classes and the cfg predicate" 0 "$total"

  printf 'fn u() {}\n' >"$tmp/crates/a/src/untracked.rs"
  check "an untracked file is not counted" 0 "$total"
  rm "$tmp/crates/a/src/untracked.rs"

  test_files=(crates/a/src/listed_tests.rs crates/a/src/gone_tests.rs)
  check "a listed test file that does not exist" 1 "listed test file is not tracked by git: crates/a/src/gone_tests.rs"
  test_files=(crates/a/src/listed_tests.rs)
  support_files=(crates/a/src/support.rs crates/a/src/gone.rs)
  check "a listed support file that does not exist" 1 "listed support file is not tracked by git: crates/a/src/gone.rs"
  support_files=(crates/a/src/support.rs)

  local name
  for name in more_tests.rs tests.rs x_loom.rs loom_model/m.rs; do
    mkdir -p "$(dirname "$tmp/crates/a/src/$name")"
    printf 'fn x() {}\n' >"$tmp/crates/a/src/$name"
    git -C "$tmp" add "crates/a/src/$name"
    check "unlisted test file $name" 1 "test file not in test_files: crates/a/src/$name"
    git -C "$tmp" rm -q -f "crates/a/src/$name"
  done

  printf 'mod outer {\n    #[cfg(test)]\n    mod tests {\n        fn t() {}\n    }\n}\n' >"$tmp/crates/a/src/indented.rs"
  git -C "$tmp" add crates/a/src/indented.rs
  check "an indented test module" 1 "crates/a/src/indented.rs: 1 test-gated inline module(s), 0 counted"
  git -C "$tmp" rm -q -f crates/a/src/indented.rs

  printf '#[cfg(test)]\n// a comment\nmod tests {\n    fn t() {}\n}\n' >"$tmp/crates/a/src/separated.rs"
  git -C "$tmp" add crates/a/src/separated.rs
  check "a comment-separated test module" 1 "crates/a/src/separated.rs: 1 test-gated inline module(s), 0 counted"
  git -C "$tmp" rm -q -f crates/a/src/separated.rs

  printf '#[cfg(test)]\n#[allow(\n    dead_code,\n)]\nmod t {\n    fn t() {}\n}\n' >"$tmp/crates/a/src/attr.rs"
  git -C "$tmp" add crates/a/src/attr.rs
  check "a test module after a multi-line attribute" 0 "$(printf '%-14s %10d %10d %10d' total 14 1 22)"
  printf 'fn p() {}\n#[cfg(test)]\n#[allow(\n    dead_code,\n)]\nfn helper() {}\n' >"$tmp/crates/a/src/attr.rs"
  check "a multi-line attribute before a non-module item" 0 "$(printf '%-14s %10d %10d %10d' total 20 1 15)"
  printf 'mod outer {\n    #[cfg(test)]\n    #[allow(\n        dead_code,\n    )]\n    mod tests {}\n}\n' >"$tmp/crates/a/src/attr.rs"
  check "an indented test module after a multi-line attribute" 1 "crates/a/src/attr.rs: 1 test-gated inline module(s), 0 counted"
  git -C "$tmp" rm -q -f crates/a/src/attr.rs

  # Phase 29b, the review of item 8: a bracket inside an attribute's string, a `cfg` over
  # several lines, and a file under a `tests/` directory.
  printf '#[cfg(test)]\n#[doc = "a [ b"]\nmod t {\n    fn t() {}\n}\n' >"$tmp/crates/a/src/attr.rs"
  git -C "$tmp" add crates/a/src/attr.rs
  check "an unbalanced [ in an attribute string" 0 "$(printf '%-14s %10d %10d %10d' total 14 1 20)"
  printf '#[cfg(test)]\n#[expect(\n    dead_code,\n    reason = "x ] y"\n)]\nmod t {\n    fn t() {}\n}\n' >"$tmp/crates/a/src/attr.rs"
  check "a ] in a string of a multi-line attribute" 0 "$(printf '%-14s %10d %10d %10d' total 14 1 23)"
  printf '#[cfg(all(\n    test,\n    not(loom)\n))]\nmod t {\n    fn t() {}\n}\n' >"$tmp/crates/a/src/attr.rs"
  check "a multi-line cfg before a test module" 0 "$(printf '%-14s %10d %10d %10d' total 14 1 22)"
  printf 'mod outer {\n    #[cfg(all(\n        test,\n    ))]\n    mod tests {}\n}\n' >"$tmp/crates/a/src/attr.rs"
  check "an indented test module after a multi-line cfg" 1 "crates/a/src/attr.rs: 1 test-gated inline module(s), 0 counted"
  git -C "$tmp" rm -q -f crates/a/src/attr.rs
  for name in x/tests/mod.rs tests/helper.rs; do
    mkdir -p "$(dirname "$tmp/crates/a/src/$name")"
    printf 'fn x() {}\n' >"$tmp/crates/a/src/$name"
    git -C "$tmp" add "crates/a/src/$name"
    check "unlisted file $name under a tests directory" 1 "test file not in test_files: crates/a/src/$name"
    git -C "$tmp" rm -q -f "crates/a/src/$name"
  done

  for name in listed_tests/child.rs listed_tests/deep/grandchild.rs; do
    mkdir -p "$(dirname "$tmp/crates/a/src/$name")"
    printf 'fn c() {}\n' >"$tmp/crates/a/src/$name"
    git -C "$tmp" add "crates/a/src/$name"
    check "unlisted child module $name of a test file" 1 "file under the module directory of a test file, not in test_files: crates/a/src/$name"
    test_files=(crates/a/src/listed_tests.rs "crates/a/src/$name")
    check "listed child module $name of a test file" 0 "$(printf '%-14s %10d %10d %10d' total 14 1 16)"
    test_files=(crates/a/src/listed_tests.rs)
    git -C "$tmp" rm -q -f "crates/a/src/$name"
  done

  awk() { return 2; }
  check "a silent awk failure" 1 "awk failed (status 2) counting crates/a/src/lib.rs"
  unset -f awk

  rm "$tmp/crates/a/src/support.rs"
  check "a tracked file missing from the working tree" 1 "tracked file missing from the working tree: crates/a/src/support.rs"

  if [ "$fails" -ne 0 ]; then
    echo "count-lines: self-test failed" >&2
    return 1
  fi
  echo "count-lines: self-test ok"
}

if [ "${1:-}" = --self-test ]; then
  self_test
  exit
fi
if [ "$#" -ne 0 ]; then
  echo "usage: $script [--self-test]" >&2
  exit 2
fi
cd "$root"
count_tree
