Fixture for the user-docs hygiene rule: user-facing documentation
(`README.md` and `docs/user/**/*.md`) must stay free of internal record IDs, internal workspace
crate names, and engine-internal jargon.

Connect to `rizzdb-server` with `psql`, or embed `rizzdb` in Rust.
Live demo at https://demo.rizzdb.com or a custom app.cloud.run domain.
See ADR-0058 for the layered SQL dialect. // VIOLATION: ADR id in user doc
Planned in MS-0024. // VIOLATION: milestone id in user doc
Tracked in IS-0044. // VIOLATION: issue id in user doc
Legacy ISS-0044 reference. // VIOLATION: legacy issue id in user doc
Built on `rizzdb-txn` and `rizzdb-lsm`. // VIOLATION: internal crate name
Verified with `SimVfs` and `nextest`. // VIOLATION: internal test jargon
Checks `.run`, `.seg`, and `.blb` checksums. // VIOLATION: internal on-disk extensions
Configured via `PinPolicy::read_write_limit`. // VIOLATION: internal Rust identifier
