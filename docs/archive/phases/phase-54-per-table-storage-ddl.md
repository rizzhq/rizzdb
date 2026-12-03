# Phase 54 — Per-Table Storage DDL (`WITH (storage = 'column' | 'row')`) (ISS-0015)

- **Status:** Done (2026-12-01)
- **Roadmap item:** ISS-0015 (follow-up `Session::read_at`/`sync` & metrics surface split into ISS-0028)
- **Goal:** Allow SQL `CREATE TABLE ... WITH (storage = 'column' | 'row')` so a single embedded RizzDB database can run true HTAP (column-primary compressed tables like `products` alongside row-primary OLTP tables like `orders` and `users`), laying the storage foundation for 1M products in 512 MiB RAM.

## Scope

1. **`rizzdb-txn` (`ddl.rs`):**
   - Add `Engine::create_table_with_storage(&self, input: TableDefInput, storage_override: Option<TableStorage>) -> Result<(TableId, Timestamp)>`.
   - Keep `Engine::create_table(&self, input)` delegating to `create_table_with_storage(input, None)`.
   - Honor explicit `TableStorage::Column` / `TableStorage::Lsm` on LSM/Column engines; reject LSM storage override on `RowStorage::Reference` engines with the existing `lsm_unsupported` error.
2. **`rizzdb-query` (`sql/parser.rs`, `sql/mod.rs`):**
   - Extend `Statement::CreateTable` with `storage: Option<TableStorage>`.
   - Parse optional trailing `WITH (storage = 'column' | 'row')` (case-insensitive option name and value; reject unknown option names or invalid values with `InvalidQuery`).
   - Pass `storage` to `engine.create_table_with_storage(...)`.
3. **`rizzdb-demo-shop` (`seed.rs`):**
   - Create `products` with `WITH (storage = 'column')` while keeping `orders`, `order_items`, `users`, `categories` row-primary.
   - Measure disk footprint & query latency before/after on `--scale medium` (`10k` products).
4. **Tests:**
   - SQL tests verifying `WITH (storage = 'column')` and `WITH (storage = 'row')` in the same DB, persistence across reopen, joins + indexes + facets, and invalid option rejection.

## Outcome

- Implemented `Engine::create_table_with_storage` in `crates/rizzdb-txn/src/ddl.rs`, optional trailing `WITH (storage = 'column' | 'row')` parsing in `crates/rizzdb-query/src/sql/parser.rs`, and execution wiring in `crates/rizzdb-query/src/sql/mod.rs`.
- Switched `products` in `crates/rizzdb-demo-shop/src/seed.rs` to `WITH (storage = 'column')` while keeping `categories`, `users`, `orders`, and `order_items` row-primary (true HTAP in one embedded DB).
- Release `--scale medium` (`10k` products, `10k` users, `40k` orders, `100k` order items) seeded in `2.87 s`; `.run` + `.idx` footprint is `1.9 MiB` (`20 MiB` including uncheckpointed WAL segments).
- Added `per_table_storage_ddl_htap_and_reopen` integration test in `crates/rizzdb-query/tests/sql.rs` verifying mixed column/row tables, invalid option rejection, secondary indexes, cross-storage joins, and persistence across reopen.
- Split remaining `Session::read_at`/`sync` and metrics surface into ISS-0028.

