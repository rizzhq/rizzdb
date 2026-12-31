# RizzDB Engine Internals

Want to *use* RizzDB in an application? Head to the [User Documentation](../user/README.md).

If you want to understand how RizzDB works under the hood, verify invariants, or build and test
locally, start here:

- **[Architecture](architecture.md)** — single-page overview of the crate DAG, core invariants,
  MVCC/commit path, row and column LSM storage, derived indexes, recovery, and query execution.
- **[Testing & Verification](testing.md)** — deterministic simulation (`SimVfs`/`SimClock`),
  oracles, differentials, fuzzing, concurrency models (`loom`/`shuttle`), and local test commands.
- **[Contributing](contributing.md)** — how RizzDB is developed, what feedback is most helpful, and
  how to build and run the verification suite locally.
- **[Architecture Decision Records](../adr/README.md)** — lasting engine design decisions.
