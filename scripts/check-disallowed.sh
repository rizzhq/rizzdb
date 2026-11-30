#!/usr/bin/env bash
# Succeeds only if clippy flags every disallowed method and type in clippy.toml on the fixture,
# proving that the ADR 0011 lint configuration is active and has no unresolvable paths. The
# fixture uses each disallowed path exactly once.
set -uo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
expected=$(grep -c 'path = ' "$root/clippy.toml")
if ! [[ "$expected" =~ ^[1-9][0-9]*$ ]]; then
  echo "check-disallowed: clippy.toml is missing or lists no disallowed path" >&2
  exit 1
fi
cd "$root/tests/fixtures/disallowed" || exit 1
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

# The fixture of each awk rule below proves that the rule fires. `fixture_count <rule>
# <file>...` prints the number of lines marked `// VIOLATION:` in the fixture files; it fails if
# a file is missing, unreadable or empty, or if its count is not a positive integer.
# `fixture_verify <rule> <expected> <report>` fails unless the rule's report on the fixture is
# exactly the marked lines; it sets `fixture_hits`.
fixture_count() {
  local rule="$1" f n total=0
  shift
  for f in "$@"; do
    if [ ! -f "$f" ] || [ ! -r "$f" ] || [ ! -s "$f" ]; then
      echo "check-disallowed: the $rule fixture ${f#"$root"/} is missing, unreadable or empty" >&2
      return 1
    fi
    n=$(grep -c '// VIOLATION:' "$f")
    if ! [[ "$n" =~ ^[1-9][0-9]*$ ]]; then
      echo "check-disallowed: the $rule fixture ${f#"$root"/} has no '// VIOLATION:' line" >&2
      return 1
    fi
    total=$((total + n))
  done
  echo "$total"
}
fixture_verify() {
  local all hits
  all=$(grep -c . <<<"$3")
  hits=$(grep -c '// VIOLATION:' <<<"$3")
  if [ "$hits" -ne "$2" ] || [ "$all" -ne "$2" ]; then
    echo "check-disallowed: the $1 check reported $all fixture lines ($hits marked), expected the $2 '// VIOLATION:' lines:" >&2
    echo "$3" >&2
    return 1
  fi
  fixture_hits=$hits
}

# Phase 16 (spec, "Reading paths"): positional slot reads of rows in rizzdb-txn, rizzdb-query,
# rizzdb-lsm (all of `rizzdb-lsm/src` since Phase 29b, which moved the column scan there) and
# rizzdb-index (since Phase 29c's I2, which moved index code there; review of item 6, F1) go
# through `Row::slot` / `Row::get_or`, which read rows stored under older definitions;
# `.values()[` is allowed only on a line marked `// slot: <why the row has the slot>` (or the
# line after such a marker). Test code (test files and an inline `#[cfg(test)]` /
# `#[cfg(all(test, …))]` module, to the end of the file) is exempt. The fixture (Phase 28)
# proves that the check fires: it must report exactly its lines marked `// VIOLATION:`; the
# check fails if one of its four source directories does not exist.
slot_reads() {
  awk '
    FNR == 1 { done = 0; marked = 0; cfg = 0 }
    done { next }
    cfg && /^#\[/ { next }
    cfg && /^(pub(\(crate\))? )?mod [a-z_0-9]+ \{/ { done = 1; next }
    { cfg = 0 }
    /^#\[cfg\((all\()?test/ { cfg = 1; next }
    /\/\/ slot:/ { if ($0 ~ /\.values\(\)\[/) { marked = 0; next } marked = 1; next }
    /\.values\(\)\[/ { if (!marked) print FILENAME ":" FNR ": " $0 }
    { marked = 0 }
  ' "$@"
}
slot_fixture="$root/tests/fixtures/slot/reads.rs"
fixture_expected=$(fixture_count slot "$slot_fixture") || exit 1
fixture_report=$(slot_reads "$slot_fixture")
fixture_verify slot "$fixture_expected" "$fixture_report" || exit 1
slot_dirs=("$root/crates/rizzdb-txn/src" "$root/crates/rizzdb-query/src" "$root/crates/rizzdb-lsm/src"
  "$root/crates/rizzdb-index/src")
for d in "${slot_dirs[@]}"; do
  if [ ! -d "$d" ]; then
    echo "check-disallowed: the slot check's directory ${d#"$root"/} does not exist (moved? update its scope)" >&2
    exit 1
  fi
done
mapfile -d '' slot_files < <(
  find "${slot_dirs[@]}" -name '*.rs' ! -name '*tests.rs' ! -name '*_loom.rs' -print0
)
if [ "${#slot_files[@]}" -eq 0 ]; then
  echo "check-disallowed: no source files found for the slot check" >&2
  exit 1
fi
slot_violations=$(slot_reads "${slot_files[@]}")
if [ -n "$slot_violations" ]; then
  echo "check-disallowed: positional slot reads without Row::slot or a '// slot:' marker:" >&2
  echo "$slot_violations" >&2
  exit 1
fi
echo "check-disallowed: slot reads ok (${#slot_files[@]} files; fixture: $fixture_hits/$fixture_expected flagged)"

# The test-item exemption of the dispatch and raw-parts checks (awk rules, prepended to each
# program; they consume the lines of test items). An item whose attribute is `#[cfg(test)]` or
# `#[cfg(all(test, …))]` (the word `test`, not `testing`), at any indentation and after other
# attributes, is exempt: an item with a brace up to the brace that closes it (brace depth,
# without parsing strings); an item on one line ending in `;` or `,` (a field, a match arm, a
# `use`) just that line, also when it follows the attribute on the attribute's own line; an
# item over several lines without a brace (a split field or arm) up to its line ending in `;`,
# or in `,` outside parentheses; an item whose brace follows on a later line (a multi-line
# signature, whose parameters end in `,` inside its parentheses) up to its first brace, then
# by depth.
# shellcheck disable=SC2016 # an awk program: `$0` and `$` are awk's, single quotes are intended
test_items='
    function braces(line,   o, c) {
      o = gsub(/\{/, "{", line); c = gsub(/\}/, "}", line); return o - c
    }
    function parens(line,   o, c) {
      o = gsub(/\(/, "(", line); c = gsub(/\)/, ")", line); return o - c
    }
    function item(line,   code) {
      code = line
      sub(/\/\/.*/, "", code)
      if (code ~ /\{/) { depth = braces(code); if (depth > 0) skip = 1; return }
      if (code ~ /[;,][ \t]*$/) return
      if (code ~ /[^ \t]/) { wait = 1; pdepth = parens(code) }
      else cfg = 1
    }
    FNR == 1 { cfg = 0; skip = 0; wait = 0 }
    skip { depth += braces($0); if (depth <= 0) skip = 0; next }
    wait {
      if ($0 ~ /\{/) { wait = 0; depth = braces($0); if (depth > 0) skip = 1 }
      else {
        pdepth += parens($0)
        if ($0 ~ /;[ \t]*$/ || (pdepth <= 0 && $0 ~ /,[ \t]*$/)) wait = 0
      }
      next
    }
    cfg && /^[ \t]*#\[/ { next }
    cfg { cfg = 0; item($0); next }
    /^[ \t]*#\[cfg\((all\()?test[),]/ { item(substr($0, index($0, ")]") + 2)); next }
'
# Phase 22 (exit 4, ADR 0026 decision 3): one type-dispatch point. Outside
# `rizzdb-core/src/types.rs` and `rizzdb-core/src/value.rs` (the definitions) and the codec's
# value and data-type tag functions (`put_value`, `get_value`, `skip_value`, `value_len`,
# `put_data_type`, `get_data_type` in `rizzdb-log/src/codec.rs`), no code under `crates/*/src`
# (`crates/rizzdb-bench` excepted: its workloads define schemas and literals as data) names a
# `Decimal`, `Date` or `Timestamp` variant of `Value`, `DataType` or `TypeKind`: in
# `Type::Variant` or `Self::Variant` form, through a glob import of those enums or a braced
# import naming the variant; an import renaming one of the enums (`DataType as T`) or a type
# alias of one (`type T = DataType;`) is flagged itself, since `T::Date` could not be told apart
# from another type's variant. Comments are not code. Test code is exempt (`test_items`; a
# brace inside a string or char literal of a test item would end or extend the exemption early
# or late; none does). The fixture proves that the check fires: it must report exactly its lines
# marked `// VIOLATION:`.
dispatch_uses() {
  awk -v exempt_fns="$1" "$test_items"'
    FNR == 1 { inbrace = 0 }
    exempt_fns != "" && $0 ~ ("^[ \t]*(pub(\\(crate\\))? )?fn (" exempt_fns ")[^A-Za-z0-9_]") {
      depth = braces($0); if (depth > 0) skip = 1; next
    }
    {
      code = $0
      sub(/\/\/.*/, "", code)
      if (inbrace) { # a braced import of the enums over several lines
        if (code ~ /(^|[^A-Za-z0-9_])(Decimal|Date|Timestamp)([^A-Za-z0-9_]|$)/)
          print FILENAME ":" FNR ": " $0
        if (code ~ /\}/) inbrace = 0
        next
      }
      if (code ~ /(Value|DataType|TypeKind|Self)::(Decimal|Date|Timestamp)([^A-Za-z0-9_]|$)/ ||
          code ~ /(Value|DataType|TypeKind)::\*/ ||
          code ~ /(^|[^A-Za-z0-9_])(Value|DataType|TypeKind)[ \t]+as[ \t]+[A-Za-z_]/ ||
          code ~ /(^|[^A-Za-z0-9_])type[ \t]+[A-Za-z0-9_]+[ \t]*=[ \t]*([A-Za-z0-9_]+::)*(Value|DataType|TypeKind)[ \t]*;/ ||
          code ~ /(Value|DataType|TypeKind)::\{([^}]*[^A-Za-z0-9_}])?(Decimal|Date|Timestamp)([^A-Za-z0-9_]|$)/)
        print FILENAME ":" FNR ": " $0
      if (code ~ /(Value|DataType|TypeKind)::\{[^}]*$/) inbrace = 1
    }
  ' "${@:2}"
}
codec_fns='put_value|get_value|skip_value|value_len|put_data_type|get_data_type'
dispatch_fixture="$root/tests/fixtures/dispatch/types.rs"
fixture_expected=$(fixture_count dispatch "$dispatch_fixture") || exit 1
fixture_report=$(dispatch_uses "$codec_fns" "$dispatch_fixture")
fixture_verify dispatch "$fixture_expected" "$fixture_report" || exit 1
mapfile -d '' dispatch_files < <(
  find "$root"/crates/*/src -name '*.rs' ! -name '*tests.rs' ! -name '*_loom.rs' \
    ! -path "$root/crates/rizzdb-bench/*" ! -path "$root/crates/rizzdb-core/src/types.rs" \
    ! -path "$root/crates/rizzdb-core/src/value.rs" ! -path "$root/crates/rizzdb-log/src/codec.rs" \
    -print0
)
if [ "${#dispatch_files[@]}" -eq 0 ]; then
  echo "check-disallowed: no source files found for the dispatch check" >&2
  exit 1
fi
dispatch_violations=$(
  dispatch_uses "" "${dispatch_files[@]}"
  dispatch_uses "$codec_fns" "$root/crates/rizzdb-log/src/codec.rs"
)
if [ -n "$dispatch_violations" ]; then
  echo "check-disallowed: Decimal, Date or Timestamp variants named outside the dispatch point (ADR 0026):" >&2
  echo "$dispatch_violations" >&2
  exit 1
fi
echo "check-disallowed: type dispatch ok (fixture: $fixture_hits/$fixture_expected flagged)"

# ADR 0028: the only `unsafe` code is the counting allocator of `rizzdb-memory`
# (`crates/rizzdb-bench/src/peak.rs`); the workspace lint is `deny`, so this check keeps any
# other file from allowing it.
peak="$root/crates/rizzdb-bench/src/peak.rs"
if ! grep -q 'allow(unsafe_code)' "$peak"; then
  echo "check-disallowed: $peak no longer allows unsafe code; update this check and ADR 0028" >&2
  exit 1
fi
unsafe_violations=$(
  grep -rnwE --include='*.rs' 'unsafe|unsafe_code' "$root/crates" "$root/tests" |
    grep -v "^$peak:" || true
)
if [ -n "$unsafe_violations" ]; then
  echo "check-disallowed: unsafe code outside crates/rizzdb-bench/src/peak.rs (ADR 0028):" >&2
  echo "$unsafe_violations" >&2
  exit 1
fi
echo "check-disallowed: unsafe confined to peak.rs ok"

# Phase 25b (exit 10, ADR 0035 decision 1): the identifiers of resident column projections and
# their machinery are deleted. None of them may appear anywhere in `crates/` or the model
# (`tests/model`, and `tests/seed` that left it), code, comments and test code included, except on a line marked
# `// legacy: <why>` (or the line after such a marker), as the slot rule allows. An identifier
# matches as a whole word: a longer name that contains one is not a use. The fixture proves that
# the check fires: it must report exactly its lines marked `// VIOLATION:`.
removed_words='ProjectionDef|ProjectionId|create_projection|drop_projection|CatalogChange::CreateProjection|CatalogChange::DropProjection|Scan::Column|AccessPath::Column|FileKind::Segment|RepKey::Projection|GenerationBuild|SwapKind|SegmentBuilder|projection_stats|wait_for_coverage'
removed_uses() {
  awk -v words="$removed_words" '
    FNR == 1 { marked = 0 }
    {
      use = ($0 ~ ("(^|[^A-Za-z0-9_])(" words ")([^A-Za-z0-9_]|$)"))
      line_marked = ($0 ~ /\/\/ legacy:/)
      if (use && !marked && !line_marked) print FILENAME ":" FNR ": " $0
      marked = line_marked && !use
    }
  ' "$@"
}
removed_fixture="$root/tests/fixtures/removed/identifiers.rs"
fixture_expected=$(fixture_count removed-identifier "$removed_fixture") || exit 1
fixture_report=$(removed_uses "$removed_fixture")
fixture_verify removed-identifier "$fixture_expected" "$fixture_report" || exit 1
mapfile -d '' removed_files < <(
  find "$root/crates" "$root/tests/model" "$root/tests/seed" -path '*/target' -prune -o -type f \
    \( -name '*.rs' -o -name '*.toml' -o -name '*.md' -o -name '*.txt' \) -print0
)
if [ "${#removed_files[@]}" -eq 0 ]; then
  echo "check-disallowed: no source files found for the removed-identifier check" >&2
  exit 1
fi
removed_violations=$(removed_uses "${removed_files[@]}")
if [ -n "$removed_violations" ]; then
  echo "check-disallowed: identifiers of retired projections without a '// legacy:' marker (ADR 0035):" >&2
  echo "$removed_violations" >&2
  exit 1
fi
echo "check-disallowed: removed identifiers ok (${#removed_files[@]} files; fixture: $fixture_hits/$fixture_expected flagged)"

# Phase 28 (spec, "Check commands"): the loom command selects its tests by the filter `loom_`
# (modules `loom_tests`, `loom_flag`, `loom_read_guard`). Under `crates/*/src`, test code
# included (comments are not code):
# - no `fn` or `mod` name may contain `loom_` after an identifier character (`bloom_x` would
#   match the filter);
# - a `fn` or `mod` whose name starts with `loom_` must be cfg(loom)-gated: it is allowed only
#   in a loom file (path `*/loom_tests.rs`, `*_loom.rs` or under `*/loom_read_guard/`), inside
#   the braces of an allowed loom module, or, for a module, as the declaration `mod loom_tests`,
#   `mod loom_flag` or `mod loom_read_guard` whose attribute lines just above (or on its line)
#   include a `#[cfg(…)]` naming `loom` and not `not(loom`;
# - a module declared from a loom file (`mod x_loom` or `#[path = "…_loom.rs"]`/`loom_tests.rs`)
#   must carry that cfg as well.
# Textual: an attribute spans one line, braces inside string literals are ignored, and a name a
# macro generates is not seen. The fixtures prove that the check fires: it must report exactly
# their lines marked `// VIOLATION:`.
loom_names() {
  awk '
    function braces(line,   o, c) {
      o = gsub(/\{/, "{", line); c = gsub(/\}/, "}", line); return o - c
    }
    FNR == 1 {
      inmod = 0; depth = 0; gated = 0; pathloom = 0
      loomfile = (FILENAME ~ /(^|\/)loom_tests\.rs$/ || FILENAME ~ /_loom\.rs$/ ||
                  FILENAME ~ /(^|\/)loom_read_guard\//)
    }
    {
      code = $0
      sub(/\/\/.*/, "", code)
      if (match(code, /#\[cfg\([^]]*\]/)) {
        attr = substr(code, RSTART, RLENGTH)
        if (attr ~ /[^A-Za-z0-9_]loom[^A-Za-z0-9_]/ && attr !~ /not\([ \t]*loom/) gated = 1
      }
      if (code ~ /#\[path[ \t]*=[ \t]*"[^"]*(_loom|loom_tests)\.rs"/) pathloom = 1
      bare = code
      gsub(/"([^"\\]|\\.)*"/, "\"\"", bare)
      bad = (bare ~ /(^|[^A-Za-z0-9_])(fn|mod)[ \t]+[A-Za-z0-9_]*[A-Za-z0-9_]loom_/)
      decl = (bare ~ /(^|[^A-Za-z0-9_])mod[ \t]+[A-Za-z_]/)
      loommod = (bare ~ /(^|[^A-Za-z0-9_])mod[ \t]+(loom_tests|loom_flag|loom_read_guard)([^A-Za-z0-9_]|$)/)
      free = loomfile || inmod
      if (decl && !free) {
        if (bare ~ /(^|[^A-Za-z0-9_])mod[ \t]+loom_/ && !(loommod && gated)) bad = 1
        if ((pathloom || bare ~ /(^|[^A-Za-z0-9_])mod[ \t]+[A-Za-z0-9_]*_loom([^A-Za-z0-9_]|$)/) && !gated)
          bad = 1
      }
      if (!free && bare ~ /(^|[^A-Za-z0-9_])fn[ \t]+loom_/) bad = 1
      if (bad) print FILENAME ":" FNR ": " $0
      if (inmod) { depth += braces(bare); if (depth <= 0) inmod = 0 }
      else if (decl && loommod && gated && bare ~ /\{/) {
        depth = braces(bare); if (depth > 0) inmod = 1
      }
      if (bare !~ /^[ \t]*(#\[[^]]*\][ \t]*)*$/ && $0 !~ /^[ \t]*\/\/\//) { gated = 0; pathloom = 0 }
    }
  ' "$@"
}
loom_fixtures=("$root/tests/fixtures/loom/names.rs" "$root/tests/fixtures/loom/gated_loom.rs")
fixture_expected=$(fixture_count loom-name "${loom_fixtures[@]}") || exit 1
fixture_report=$(loom_names "${loom_fixtures[@]}")
fixture_verify loom-name "$fixture_expected" "$fixture_report" || exit 1
mapfile -d '' loom_files < <(find "$root"/crates/*/src -name '*.rs' -print0)
if [ "${#loom_files[@]}" -eq 0 ]; then
  echo "check-disallowed: no source files found for the loom-name check" >&2
  exit 1
fi
loom_violations=$(loom_names "${loom_files[@]}")
if [ -n "$loom_violations" ]; then
  echo "check-disallowed: fn or mod names that the loom filter 'loom_' would select outside cfg(loom) code:" >&2
  echo "$loom_violations" >&2
  exit 1
fi
echo "check-disallowed: loom names ok (${#loom_files[@]} files; fixture: $fixture_hits/$fixture_expected flagged)"

# Phase 29a (criterion 6): `Column::raw_parts_mut` hands out a column's parts unchecked; it is
# named only in `rizzdb-core/src/batch.rs` (its definition) and in `rizzdb-lsm/src/encoding.rs`
# (the column decoders, which call `debug_assert_parts` before returning: a check in debug
# builds only, empty in release builds). A use is the word
# `raw_parts_mut` in code (comments are not code). Test code is exempt as in the dispatch
# check (`test_items`; test files and directories are not scanned). The fixture proves that the
# check fires: it must report exactly its lines marked `// VIOLATION:`.
raw_parts_uses() {
  awk "$test_items"'
    {
      code = $0
      sub(/\/\/.*/, "", code)
      if (code ~ /(^|[^A-Za-z0-9_])raw_parts_mut([^A-Za-z0-9_]|$)/) print FILENAME ":" FNR ": " $0
    }
  ' "$@"
}
raw_parts_fixture="$root/tests/fixtures/raw_parts/uses.rs"
fixture_expected=$(fixture_count raw-parts "$raw_parts_fixture") || exit 1
fixture_report=$(raw_parts_uses "$raw_parts_fixture")
fixture_verify raw-parts "$fixture_expected" "$fixture_report" || exit 1
mapfile -d '' raw_parts_files < <(
  find "$root"/crates/*/src "$root/tests/model/src" "$root/tests/seed/src" -name '*.rs' \
    ! -name '*tests.rs' \
    ! -name '*_loom.rs' ! -path "$root/crates/rizzdb-core/src/batch.rs" \
    ! -path "$root/crates/rizzdb-lsm/src/encoding.rs" -print0
)
if [ "${#raw_parts_files[@]}" -eq 0 ]; then
  echo "check-disallowed: no source files found for the raw-parts check" >&2
  exit 1
fi
raw_parts_violations=$(raw_parts_uses "${raw_parts_files[@]}")
if [ -n "$raw_parts_violations" ]; then
  echo "check-disallowed: Column::raw_parts_mut outside batch.rs and the column decoders (encoding.rs):" >&2
  echo "$raw_parts_violations" >&2
  exit 1
fi
echo "check-disallowed: raw parts confined ok (${#raw_parts_files[@]} files; fixture: $fixture_hits/$fixture_expected flagged)"

# Phase 29a (criterion 4, spec "The `testing` feature"): no build without dev-dependencies has
# test machinery. (a) `cargo tree -e features,no-dev --workspace --target all` names no
# `testing` or `verify` feature: no member enables one through a normal dependency, on any
# target (`--target all` also resolves `[target.'cfg(…)'.dependencies]` tables that the host
# does not match; tests get the features through their dev-dependencies). (b) Under
# `crates/*/src`, a `pub` or `pub(crate)` `mod testing` or `struct TestHooks` line has, among
# the attribute lines just above it, a line that is exactly `#[cfg(feature = "testing")]`
# (leading whitespace allowed; not a `cfg_attr` naming the feature, not `cfg(any(test, …))`);
# a `pub(crate)` one may instead have a line that is exactly `#[cfg(test)]` (a unit-test
# helper module, which no other crate can reach). (c) Under `crates/*/src`, no `cfg(…)`,
# `cfg!(…)` or `cfg_attr(…)` names both `test` and `feature = "testing"` (the feature only,
# never `cfg(any(test, …))` or `cfg(all(test, …))`), except `cfg(all(feature = "testing",
# not(loom)))`. Comments are not code; rule (c) reads one line at a time. The fixtures prove
# that the rules fire: each must report exactly its lines marked `// VIOLATION:`.
tree_features() {
  grep -E 'feature "(testing|verify)"' "$@"
}
testing_gates() {
  awk '
    FNR == 1 { feature = 0; unit = 0 }
    {
      code = $0
      sub(/\/\/.*/, "", code)
      if (code ~ /^[ \t]*#\[/) {
        if (code ~ /^[ \t]*#\[cfg\(feature[ \t]*=[ \t]*"testing"\)\][ \t]*$/) feature = 1
        if (code ~ /^[ \t]*#\[cfg\(test\)\][ \t]*$/) unit = 1
        next
      }
      if (code ~ /^[ \t]*pub(\(crate\))?[ \t]+(mod[ \t]+testing|struct[ \t]+TestHooks)([^A-Za-z0-9_]|$)/) {
        crate = (code ~ /^[ \t]*pub\(crate\)/)
        if (!feature && !(crate && unit)) print FILENAME ":" FNR ": " $0
      }
      feature = 0; unit = 0
    }
  ' "$@"
}
test_feature_cfgs() {
  awk '
    {
      code = $0
      sub(/\/\/.*/, "", code)
      rest = code
      bad = 0
      while (match(rest, /(^|[^A-Za-z0-9_])cfg(_attr|!)?[ \t]*\(/)) {
        start = RSTART + RLENGTH - 1
        depth = 0
        for (i = start; i <= length(rest); i++) {
          ch = substr(rest, i, 1)
          if (ch == "(") depth++
          else if (ch == ")") { depth--; if (depth == 0) break }
        }
        expr = substr(rest, RSTART, i - RSTART + 1)
        rest = substr(rest, i + 1)
        flat = expr
        gsub(/[ \t]/, "", flat)
        sub(/^[^c]*/, "", flat)
        if (flat == "cfg(all(feature=\"testing\",not(loom)))") continue
        if (flat ~ /feature="testing"/ && flat ~ /[(,]test[),]/) bad = 1
      }
      if (bad) print FILENAME ":" FNR ": " $0
    }
  ' "$@"
}
tree_fixture="$root/tests/fixtures/testing/tree.txt"
fixture_expected=$(fixture_count tree-feature "$tree_fixture") || exit 1
fixture_report=$(tree_features "$tree_fixture")
fixture_verify tree-feature "$fixture_expected" "$fixture_report" || exit 1
tree_hits=$fixture_hits
if ! tree=$(cd "$root" && cargo tree --quiet -e features,no-dev --workspace --target all 2>&1) ||
  ! grep -q '^rizzdb-txn v' <<<"$tree"; then
  echo "check-disallowed: cargo tree -e features,no-dev --workspace --target all failed:" >&2
  echo "$tree" >&2
  exit 1
fi
tree_violations=$(tree_features <<<"$tree" || true)
if [ -n "$tree_violations" ]; then
  echo "check-disallowed: a build without dev-dependencies enables a testing or verify feature:" >&2
  echo "$tree_violations" >&2
  exit 1
fi
gates_fixture="$root/tests/fixtures/testing/gates.rs"
fixture_expected=$(fixture_count testing-gate "$gates_fixture") || exit 1
fixture_report=$(testing_gates "$gates_fixture")
fixture_verify testing-gate "$fixture_expected" "$fixture_report" || exit 1
gate_hits=$fixture_hits gate_expected=$fixture_expected
mapfile -d '' gate_files < <(find "$root"/crates/*/src -name '*.rs' -print0)
if [ "${#gate_files[@]}" -eq 0 ]; then
  echo "check-disallowed: no source files found for the testing-gate check" >&2
  exit 1
fi
gate_violations=$(testing_gates "${gate_files[@]}")
if [ -n "$gate_violations" ]; then
  echo "check-disallowed: 'mod testing' or 'struct TestHooks' without a '#[cfg(feature = \"testing\")]' line:" >&2
  echo "$gate_violations" >&2
  exit 1
fi
cfgs_fixture="$root/tests/fixtures/testing/cfgs.rs"
fixture_expected=$(fixture_count testing-cfg "$cfgs_fixture") || exit 1
fixture_report=$(test_feature_cfgs "$cfgs_fixture")
fixture_verify testing-cfg "$fixture_expected" "$fixture_report" || exit 1
cfg_violations=$(test_feature_cfgs "${gate_files[@]}")
if [ -n "$cfg_violations" ]; then
  echo "check-disallowed: a cfg naming both test and feature = \"testing\" (use the feature only):" >&2
  echo "$cfg_violations" >&2
  exit 1
fi
echo "check-disallowed: testing feature ok (cargo tree no-dev, all targets: none; fixture: $tree_hits flagged; testing gates: ${#gate_files[@]} files, fixture: $gate_hits/$gate_expected flagged; test-and-feature cfgs: fixture: $fixture_hits/$fixture_expected flagged)"

# Phase 29c (review of item 7, F3): the index crate's test hooks are `pub` items of a library, so
# an ungated one is not caught by `dead_code` as it was in `rizzdb-txn`. In
# `crates/rizzdb-index/src`, an item whose doc comment starts with `**Test support**` or
# `**Test only**` must have a `cfg` requiring `feature = "testing"` on itself or on an enclosing
# block (`scripts/check_index_gates.py`; `src/testing.rs` and `src/testing/`, gated in `lib.rs`,
# are skipped). The fixture must report exactly its lines marked `// VIOLATION:`.
index_gates_fixture="$root/tests/fixtures/index_gates/gates.rs"
fixture_expected=$(fixture_count index-gate "$index_gates_fixture") || exit 1
fixture_report=$(python3 "$root/scripts/check_index_gates.py" "$index_gates_fixture")
fixture_verify index-gate "$fixture_expected" "$fixture_report" || exit 1
mapfile -d '' index_gate_files < <(find "$root/crates/rizzdb-index/src" -name '*.rs' -print0)
if [ "${#index_gate_files[@]}" -eq 0 ]; then
  echo "check-disallowed: no source files found for the index-gate check" >&2
  exit 1
fi
if ! index_gate_violations=$(python3 "$root/scripts/check_index_gates.py" "${index_gate_files[@]}"); then
  echo "check-disallowed: a test-support item of rizzdb-index without a 'feature = \"testing\"' gate:" >&2
  echo "$index_gate_violations" >&2
  exit 1
fi
echo "check-disallowed: index test gates ok (${#index_gate_files[@]} files; fixture: $fixture_hits/$fixture_expected flagged)"

# Phase 29b (M4, step Q3): `rizzdb_model` is not named under `crates/*/src` outside
# `rizzdb-bench`, test code included. The model depends on `rizzdb-query` (from Q5), so a unit test
# that used the model's query types would see two instances of `rizzdb-query` (the model's and
# the test build's own); unit tests take their seeds from `rizzdb-seed`. Integration tests
# (`crates/*/tests`) link one instance and may use the model. A use is the word `rizzdb_model` in
# code (comments and string literals are not code). The fixture proves that the check fires: it
# must report exactly its lines marked `// VIOLATION:`.
model_uses() {
  awk '
    {
      code = $0
      gsub(/"([^"\\]|\\.)*"/, "\"\"", code)
      sub(/\/\/.*/, "", code)
      if (code ~ /(^|[^A-Za-z0-9_])rizzdb_model([^A-Za-z0-9_]|$)/) print FILENAME ":" FNR ": " $0
    }
  ' "$@"
}
model_fixture="$root/tests/fixtures/model/uses.rs"
fixture_expected=$(fixture_count model-use "$model_fixture") || exit 1
fixture_report=$(model_uses "$model_fixture")
fixture_verify model-use "$fixture_expected" "$fixture_report" || exit 1
mapfile -d '' model_files < <(
  find "$root"/crates/*/src -name '*.rs' ! -path "$root/crates/rizzdb-bench/src/*" -print0
)
if [ "${#model_files[@]}" -eq 0 ]; then
  echo "check-disallowed: no source files found for the model-use check" >&2
  exit 1
fi
model_violations=$(model_uses "${model_files[@]}")
if [ -n "$model_violations" ]; then
  echo "check-disallowed: rizzdb_model named under crates/*/src outside rizzdb-bench (unit tests use rizzdb_seed):" >&2
  echo "$model_violations" >&2
  exit 1
fi
echo "check-disallowed: model uses ok (${#model_files[@]} files; fixture: $fixture_hits/$fixture_expected flagged)"

# Phase 29c (ADR 0041 decisions 2 and 7): invariants that crate privacy enforced while the
# foundation and the index code were modules of `rizzdb-txn` (the single-writer rule of the
# synchronous set, the commit-section flag, the publication protocol's entry points) are kept
# by these rules (review of items 4-5, findings 1, 3, 4 and 5).
# (a) Dependency direction: in the direct edges of every workspace member from `cargo
#     metadata --no-deps` (normal, dev and build, every target; path, registry and git
#     dependencies alike, matched by name), only `rizzdb-txn` depends on `rizzdb-index`, and only
#     `rizzdb-index` and `rizzdb-txn` depend on `rizzdb-base`; a crate's dev edge to itself (29a's
#     `testing` pattern) is excepted. The two crates' own edges are allow-listed: `rizzdb-base`
#     depends only on `rizzdb-core`, `rizzdb-log` and `loom`; `rizzdb-index` only on those, on
#     `rizzdb-base`, `roaring` and `crc32c`, and in dev on `rizzdb-seed`, `proptest`, `rand` and
#     `rand_chacha` (so not on `rizzdb-lsm`, criterion 2 of the phase). The edges are printed as
#     `FROM -> TO (KIND)`, the form of the fixture. No `Cargo.toml` under the root outside the
#     workspace's members (a nested workspace, an excluded package; `target/`, `.git/` and
#     `refs/` are not looked at) names `rizzdb-base` or `rizzdb-index`, so no crate escapes (a)
#     by not being a member; the root's `[workspace.dependencies]` declares them.
# (b) Re-exported foundation types carry `#[doc(hidden)]` methods to the crates above (ADR
#     0041 decision 7's residual): no code of `rizzdb-query` or `rizzdb-bench` (every `.rs` file,
#     tests included) names `Subscription`, `Published`, `LockStats`, `WaitHistogram`, `Timed`
#     or `subscribe_at_current`, or calls a distinctive hidden method (`cancel`, `with_locks`,
#     `without_patches`, `queued_mutations`, `lock_ranked`, `lock_std`, `record_wait`,
#     `BitmapScan::as_request`) on any receiver (`scripts/check_foundation_names.py hidden`:
#     comments and literals are not code, paths may span lines). Neither crate names those types today; a value of them cannot be
#     obtained from the engine's API without naming one of them or that function.
# (c) `rizzdb_txn::locks` re-exports exactly `BUCKETS`, `LockClass`, `LockStats`,
#     `LockStatsSnapshot`, `WORK_BOUND` and `rank`, and no other file of `rizzdb-txn` re-exports
#     from `rizzdb_base::locks` but the crate root's `WaitHistogram`
#     (`scripts/check_foundation_names.py reexports`; ADR 0041 decision 8).
# The fixtures prove that rules (a) and (b) fire: each must report exactly its lines marked
# `// VIOLATION:`.
dep_edges() {
  python3 -c '
import json, sys
for pkg in json.load(sys.stdin)["packages"]:
    for dep in pkg["dependencies"]:
        print(pkg["name"] + " -> " + dep["name"] + " (" + (dep["kind"] or "normal") + ")")
'
}
dep_violations() {
  awk '
    BEGIN {
      split("rizzdb-core rizzdb-log loom", a, " "); for (k in a) base_out[a[k]] = 1
      split("rizzdb-core rizzdb-log rizzdb-base roaring crc32c loom", a, " "); for (k in a) index_out[a[k]] = 1
      split("rizzdb-seed proptest rand rand_chacha", a, " "); for (k in a) index_dev[a[k]] = 1
    }
    {
      line = $0
      sub(/[ \t]*\/\/.*/, "", line)
      n = split(line, f, /[ \t]+/)
      if (n != 4 || f[2] != "->") next
      from = f[1]; to = f[3]; kind = f[4]
      if (from == to && kind == "(dev)") next
      if (to == "rizzdb-index" && from != "rizzdb-txn") print $0
      else if (to == "rizzdb-base" && from != "rizzdb-txn" && from != "rizzdb-index") print $0
      else if (from == "rizzdb-base" && !(to in base_out)) print $0
      else if (from == "rizzdb-index" && !(to in index_out) && !(kind == "(dev)" && to in index_dev)) print $0
    }
  ' "$@"
}
hidden_calls() {
  python3 "$root/scripts/check_foundation_names.py" hidden "$@"
}
edges_fixture="$root/tests/fixtures/deps/edges.txt"
fixture_expected=$(fixture_count dependency-edge "$edges_fixture") || exit 1
fixture_report=$(dep_violations "$edges_fixture")
fixture_verify dependency-edge "$fixture_expected" "$fixture_report" || exit 1
edge_hits=$fixture_hits edge_expected=$fixture_expected
if ! metadata=$(cd "$root" && cargo metadata --quiet --format-version 1 --no-deps 2>&1) ||
  ! edges=$(dep_edges <<<"$metadata") ||
  ! grep -qx 'rizzdb-txn -> rizzdb-base (normal)' <<<"$edges"; then
  echo "check-disallowed: cargo metadata failed or lists no edge rizzdb-txn -> rizzdb-base:" >&2
  echo "${edges:-${metadata:0:2000}}" >&2
  exit 1
fi
edge_violations=$(dep_violations <<<"$edges")
if [ -n "$edge_violations" ]; then
  echo "check-disallowed: dependency edges against ADR 0041 decision 2 (only rizzdb-txn depends on rizzdb-index; only rizzdb-index and rizzdb-txn on rizzdb-base; the two crates' own edges allow-listed):" >&2
  echo "$edge_violations" >&2
  exit 1
fi
if ! members=$(python3 -c '
import json, sys
for pkg in json.load(sys.stdin)["packages"]:
    print(pkg["manifest_path"])
' <<<"$metadata"); then
  echo "check-disallowed: cannot list the workspace members' manifests" >&2
  exit 1
fi
mapfile -d '' manifests < <(
  find "$root" \( -name target -o -name .git -o -path "$root/refs" \) -prune -o -name Cargo.toml -type f -print0
)
outside=()
for m in "${manifests[@]}"; do
  if [ "$m" != "$root/Cargo.toml" ] && ! grep -qxF "$m" <<<"$members" &&
    grep -Eq '(^|[^A-Za-z0-9_-])rizzdb-(base|index)([^A-Za-z0-9_-]|$)' "$m"; then
    outside+=("${m#"$root"/}")
  fi
done
if [ "${#outside[@]}" -ne 0 ]; then
  echo "check-disallowed: a manifest outside the workspace's members names rizzdb-base or rizzdb-index:" >&2
  printf '  %s\n' "${outside[@]}" >&2
  exit 1
fi
hidden_fixture="$root/tests/fixtures/deps/hidden_calls.rs"
fixture_expected=$(fixture_count hidden-call "$hidden_fixture") || exit 1
fixture_report=$(hidden_calls "$hidden_fixture")
fixture_verify hidden-call "$fixture_expected" "$fixture_report" || exit 1
hidden_dirs=("$root/crates/rizzdb-query" "$root/crates/rizzdb-bench")
for d in "${hidden_dirs[@]}"; do
  if [ ! -d "$d" ]; then
    echo "check-disallowed: the hidden-call check's directory ${d#"$root"/} does not exist" >&2
    exit 1
  fi
done
mapfile -d '' hidden_files < <(find "${hidden_dirs[@]}" -path '*/target' -prune -o -name '*.rs' -print0)
if [ "${#hidden_files[@]}" -eq 0 ]; then
  echo "check-disallowed: no source files found for the hidden-call check" >&2
  exit 1
fi
hidden_violations=$(hidden_calls "${hidden_files[@]}")
if [ -n "$hidden_violations" ]; then
  echo "check-disallowed: rizzdb-query or rizzdb-bench names a re-exported foundation type or calls a #[doc(hidden)] method (ADR 0041 decision 7):" >&2
  echo "$hidden_violations" >&2
  exit 1
fi
mapfile -d '' txn_files < <(find "$root/crates/rizzdb-txn/src" -name '*.rs' -print0)
if ! reexport_violations=$(python3 "$root/scripts/check_foundation_names.py" reexports "${txn_files[@]}"); then
  echo "check-disallowed: rizzdb_txn::locks must re-export exactly BUCKETS, LockClass, LockStats, LockStatsSnapshot, WORK_BOUND and rank, and nothing else of rizzdb-txn but the root's WaitHistogram (ADR 0041 decision 8):" >&2
  echo "$reexport_violations" >&2
  exit 1
fi
echo "check-disallowed: dependency direction ok ($(grep -c . <<<"$edges") edges; fixture: $edge_hits/$edge_expected flagged; ${#manifests[@]} manifests); hidden calls ok (${#hidden_files[@]} files; fixture: $fixture_hits/$fixture_expected flagged); lock re-exports ok (${#txn_files[@]} files)"
