#!/usr/bin/env bash
# Shallow-clone open-source databases used as design references into refs/ (gitignored).
# Re-running updates existing clones. See docs/references.md for what to study in each.
set -euo pipefail

cd "$(dirname "$0")/.."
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
)

for entry in "${repos[@]}"; do
  read -r name url <<<"$entry"
  dir="refs/$name"
  if [ -d "$dir/.git" ]; then
    echo "updating $name"
    git -C "$dir" fetch --depth 1 origin HEAD && git -C "$dir" reset --hard FETCH_HEAD
  else
    echo "cloning $name"
    git clone --depth 1 "$url" "$dir"
  fi
done
