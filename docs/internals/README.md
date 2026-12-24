# RizzDB Engine Internals

Want to *use* RizzDB in an application? Head to the [User Documentation](../user/README.md).

If you want to understand how RizzDB works under the hood, verify invariants, or contribute
feedback and code, start here:

- **[Architecture](architecture.md)** — single-page overview of the crate DAG, core invariants,
  MVCC/commit path, row and column LSM storage, derived indexes, recovery, and query execution.
- **[Testing & Verification](testing.md)** — deterministic simulation (`SimVfs`/`SimClock`),
  oracles, differentials, fuzzing, concurrency models (`loom`/`shuttle`), and everyday commands.
- **[Contributing](contributing.md)** — how RizzDB is developed (AI-driven implementation under
  human direction), how database engineers and users can contribute, and local build/test setup.

For active project direction and records, see the [Roadmap](../project/roadmap.md),
[Development Process](../project/development-process.md),
[Reference Databases](../project/references.md), and [ADRs](../records/adr/README.md).
