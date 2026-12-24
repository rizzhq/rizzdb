# Project Records & History

This directory holds RizzDB's append-only and structured engineering records. Living user and
contributor documentation lives in [`docs/user/`](../user/README.md) and
[`docs/internals/`](../internals/README.md); active process and roadmap docs live in
[`docs/project/`](../project/roadmap.md).

| Directory | Contents | Retention |
| --- | --- | --- |
| [`adr/`](adr/README.md) | Architecture Decision Records (`ADR-NNNN`) — lasting design, format, and contract decisions. | Append-only (amend rather than rewrite). |
| [`issues/`](issues/README.md) | Work records (`IS-XXXX`, Base32 IDs) — problem statements, plans, and outcomes. | Permanent record (`scripts/records.py`). |
| [`milestones/`](milestones/README.md) | Milestone plans, exit-criterion verdicts, and retrospectives (`MS-NNNN`). | Permanent record (`scripts/records.py`). |
| [`reviews/`](reviews/README.md) | Independent code/architecture audits and their reproducer scripts. | Permanent record (`scripts/records.py review list`). |
| [`experiments/`](experiments/README.md) | Standing cross-database benchmarks, point-in-time evaluations, and raw-output manifest (`runs.tsv`). | Updated on benchmark runs. |
| [`archive/`](archive/) | Superseded historical documents (early P0–P4 plans, phase specs, legacy reviews, superseded `target-architecture.md`). | Frozen historical archive (not kept current). |
