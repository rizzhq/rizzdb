#!/usr/bin/env bash
# Shallow-clone open-source databases used as design references into refs/ (gitignored).
# Re-running updates existing clones. See docs/references.md for what to study in each.
# A repository that fails to clone is reported and skipped, so one unreachable upstream does not
# fail the cloud environment's setup script.
set -uo pipefail

cd "$(dirname "$0")/.." || exit 1
mkdir -p refs

repos=(
  "postgres      https://github.com/postgres/postgres.git"
  "sqlite        https://github.com/sqlite/sqlite.git"
  "datafusion    https://github.com/apache/datafusion.git"
  "duckdb        https://github.com/duckdb/duckdb.git"
  "leveldb       https://github.com/google/leveldb.git"
  "toydb         https://github.com/erikgrinaker/toydb.git"
  "redb          https://github.com/cberner/redb.git"
  "tigerbeetle   https://github.com/tigerbeetle/tigerbeetle.git"
  "roaring-rs    https://github.com/RoaringBitmap/roaring-rs.git"
  "tikv          https://github.com/tikv/tikv.git"
  "tiflash       https://github.com/pingcap/tiflash.git"
  "rocksdb       https://github.com/facebook/rocksdb.git"
  "arrow-rs      https://github.com/apache/arrow-rs.git"
  "sqlparser-rs  https://github.com/apache/datafusion-sqlparser-rs.git"
  "sqllogictest-rs https://github.com/risinglightdb/sqllogictest-rs.git"
  "pgwire        https://github.com/sunng87/pgwire.git"
)

failed=()
for entry in "${repos[@]}"; do
  read -r name url <<<"$entry"
  dir="refs/$name"
  if [ -d "$dir/.git" ]; then
    echo "updating $name"
    git -C "$dir" fetch -q --depth 1 origin HEAD && git -C "$dir" reset -q --hard FETCH_HEAD \
      || failed+=("$name")
  else
    echo "cloning $name"
    git clone -q --depth 1 "$url" "$dir" || { rm -rf "$dir"; failed+=("$name"); }
  fi
done

if [ "${#failed[@]}" -gt 0 ]; then
  echo "not fetched: ${failed[*]}" >&2
fi
